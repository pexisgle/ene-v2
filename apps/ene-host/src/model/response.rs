use super::*;
use std::time::Instant;

fn initial_request(
    prompt: &Prompt<'_>,
    tools: Vec<ToolDefinition>,
    max_tokens: Option<u64>,
    options: GenerationOptions,
) -> CompletionRequest {
    let mut request = CompletionRequest::new(format!(
        "[Current context]\n{}\n[Latest input]\n{}",
        prompt.dynamic, prompt.input
    ))
    .options(options);
    request.chat_history.splice(
        0..0,
        std::iter::once(Message::system(prompt.system))
            .chain((!prompt.summary.is_empty()).then(|| {
                Message::system(format!("Previous conversation summary: {}", prompt.summary))
            }))
            .chain(prompt.history.iter().map(|message| match message.role {
                Role::User => Message::user(&message.text),
                Role::Assistant => Message::assistant(&message.text),
                Role::Trigger => Message::user(format!("[Host event] {}", message.text)),
            }))
            .map(Arc::new),
    );
    request.tools = tools.into_iter().map(Arc::new).collect();
    request.max_tokens = max_tokens;
    request
}

impl Model {
    /// The request a speculative draft streams from, with the token estimate a
    /// reply that never reaches `respond` reports as its usage.
    ///
    /// The prompt and tools are fitted exactly as `respond` fits them, so a
    /// draft answers the question the committed turn would have asked.
    pub(crate) fn draft_request(
        &self,
        prompt: Prompt<'_>,
        tools: Vec<ToolDefinition>,
    ) -> Result<(CompletionRequest, usize)> {
        self.capped_request(prompt, tools, self.output_limit())
    }

    /// The request a turn streams one answer from, fitted as `respond` fits it
    /// and capped to `max_tokens`, which is how the quick reply answers in a
    /// clause or two instead of composing a reply.
    ///
    /// Answers the request and the estimate a reply that never reaches
    /// `respond` reports as its usage.
    pub(crate) fn capped_request(
        &self,
        prompt: Prompt<'_>,
        tools: Vec<ToolDefinition>,
        max_tokens: Option<u64>,
    ) -> Result<(CompletionRequest, usize)> {
        let tool_bytes = serde_json::to_vec(&tools)?.len();
        let budget = self.budget();
        let prompt = prompt.fit(budget.saturating_sub(tool_bytes + 512))?;
        let estimated = prompt
            .estimated_tokens()
            .saturating_add(estimated_tokens(tool_bytes));
        Ok((
            initial_request(&prompt, tools, max_tokens, self.options()),
            estimated,
        ))
    }

    pub(crate) async fn respond<F, O, T>(
        &self,
        prompt: Prompt<'_>,
        tools: Vec<ToolDefinition>,
        cancel: &CancellationToken,
        progress: Option<tokio::sync::mpsc::Sender<Option<String>>>,
        mut invoke: F,
    ) -> Result<ModelReply>
    where
        F: FnMut(ToolCall) -> O,
        O: Future<Output = Result<T>>,
        T: Into<ToolOutput>,
    {
        // The context budget counts bytes, so tool definitions are weighed in
        // the same unit before they are converted for the usage report.
        let tool_bytes = serde_json::to_vec(&tools)?.len();
        let budget = self.budget();
        let history_len = prompt.history.len();
        let prompt = prompt.fit(budget.saturating_sub(tool_bytes + 512))?;
        let estimated = prompt
            .estimated_tokens()
            .saturating_add(estimated_tokens(tool_bytes));
        let mut usage = TurnUsage {
            budget,
            // A trimmed history was charged the whole budget, which the usage
            // report states in tokens like the provider figures it mixes with.
            tokens: if prompt.history.len() < history_len {
                estimated_tokens(budget)
            } else {
                0
            },
        };
        let mut request = initial_request(&prompt, tools, self.output_limit(), self.options());
        let mut tool_context = 0;
        let mut image_message: Option<usize> = None;
        let mut rounds = 0;
        loop {
            let response = tokio::select! {
                () = cancel.cancelled() => anyhow::bail!("turn cancelled"),
                response = self.reply(&request, progress.as_ref()) => response?,
            };
            let reported = response
                .usage
                .total_tokens
                .or(response.usage.input_tokens)
                .and_then(|tokens| usize::try_from(tokens).ok())
                .filter(|tokens| *tokens > 0);
            usage.tokens = usage.tokens.max(reported.unwrap_or(estimated));
            match response.stop() {
                StopReason::Stop | StopReason::Length => {
                    return Ok(ModelReply {
                        text: response.text(),
                        usage,
                    });
                }
                StopReason::ToolUse => {
                    rounds += 1;
                    ensure!(rounds <= MAX_TOOL_ROUNDS, "tool round limit reached");
                    if let Some(progress) = &progress {
                        let _closed = progress.send(None).await;
                    }
                    let message = response.message().context("missing tool call message")?;
                    tool_context += serde_json::to_vec(&message)?.len();
                    request.chat_history.push(Arc::new(message));
                    let round = request.chat_history.len();
                    for call in response.tool_calls() {
                        let output = if request
                            .tools
                            .iter()
                            .any(|tool| tool.name == call.function.name)
                        {
                            invoke(call.clone()).await.map_or_else(
                                |_| String::from("Operation failed or was refused.").into(),
                                Into::into,
                            )
                        } else {
                            String::from("Tool unavailable for this turn.").into()
                        };
                        // Cut on a character boundary, so text charged to the
                        // budget by length stays inside the limit.
                        let text =
                            &output.text[..output.text.floor_char_boundary(TOOL_OUTPUT_BYTES)];
                        tool_context += text.len() + 128;
                        let mut content = vec![ToolResultContent::text(text)];
                        if let Some(frame) = output.frame {
                            use base64::Engine as _;
                            if let Some(index) = image_message.replace(request.chat_history.len())
                                && let Message::User { content } =
                                    Arc::make_mut(&mut request.chat_history[index])
                            {
                                for part in content {
                                    if let UserContent::ToolResult(result) = part {
                                        result.content.retain(|item| {
                                            !matches!(item, ToolResultContent::Image(_))
                                        });
                                    }
                                }
                            }
                            content.push(ToolResultContent::Image(Image {
                                data: DocumentSourceKind::Base64(
                                    base64::engine::general_purpose::STANDARD.encode(frame.jpeg),
                                ),
                                media_type: Some(ImageMediaType::JPEG),
                                ..Default::default()
                            }));
                        }
                        request
                            .chat_history
                            .push(Arc::new(Message::tool_results(vec![call.result(content)])));
                    }
                    let image_cost = usize::from(image_message.is_some()) * SCREEN_FRAME_BYTES;
                    if rounds == MAX_TOOL_ROUNDS {
                        request.tools.clear();
                    }
                    if tool_context + image_cost > self.budget() / 2 {
                        tool_context = shed_older_tool_outputs(&mut request.chat_history, round)?;
                    }
                    ensure!(
                        tool_context + image_cost <= self.budget() / 2,
                        "tool outputs exceed context"
                    );
                }
                _ => anyhow::bail!("unhandled completion status"),
            }
        }
    }

    /// Streams one reply, forwarding text deltas when a client is listening.
    pub(crate) async fn reply(
        &self,
        request: &CompletionRequest,
        progress: Option<&tokio::sync::mpsc::Sender<Option<String>>>,
    ) -> Result<CompletionResponse> {
        if let super::Adapter::Plugin(plugin) = &self.adapter {
            return Box::pin(plugin.generate(&self.selection.model, request, progress)).await;
        }
        let adapter = self.completion()?;
        let Some(progress) = progress else {
            return adapter.call(request.clone()).await.map_err(provider_error);
        };
        let mut stream = adapter.stream(request.clone()).map_err(provider_error)?;
        let mut text = String::new();
        let mut last_flush = Instant::now();
        while let Some(item) = stream.next().await {
            if let rig_core::streaming::Item::Event(rig_core::streaming::StreamEvent::Text {
                text: delta,
                ..
            }) = item.map_err(provider_error)?
            {
                text.push_str(&delta);
                if flush_due(&text, &delta, last_flush.elapsed()) {
                    let _closed = progress.send(Some(std::mem::take(&mut text))).await;
                    last_flush = Instant::now();
                }
            }
        }
        if !text.is_empty() {
            let _closed = progress.send(Some(text)).await;
        }
        stream.finish().await.map_err(provider_error)
    }
}

/// Characters a listener can start speaking on before the rest of the reply
/// exists: a clause or a sentence boundary.
const CLAUSE_BREAKS: &[char] = &[
    '。', '！', '？', '、', '.', '!', '?', ',', ':', '：', ';', '；', '\n', '…', '—',
];

/// The buffer length that leaves without a boundary, in characters.
const FLUSH_CHARS: usize = 4;

/// The longest a delta waits for the stream to give it a boundary.
const FLUSH_INTERVAL: Duration = Duration::from_millis(20);

/// Whether the buffered `text` should reach the listener now.
///
/// A boundary or a few characters flush immediately, and anything that waited
/// longer than `FLUSH_INTERVAL` leaves without one: the first clause is worth
/// more than a tidy sentence.
fn flush_due(text: &str, delta: &str, waited: Duration) -> bool {
    delta.contains(CLAUSE_BREAKS) || text.chars().count() >= FLUSH_CHARS || waited >= FLUSH_INTERVAL
}

pub(crate) struct ModelReply {
    pub(crate) text: String,
    pub(crate) usage: TurnUsage,
}

#[derive(Clone, Copy)]
pub(crate) struct TurnUsage {
    /// The context budget in bytes, as `Model::budget` reports it.
    pub(crate) budget: usize,
    /// The estimated tokens the turn consumed, whichever unit the provider
    /// reports usage in.
    pub(crate) tokens: usize,
}

pub(crate) struct ToolOutput {
    pub text: String,
    pub frame: Option<ene_rpc::ScreenFrame>,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self { text, frame: None }
    }
}

pub(crate) fn truncate(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

/// The budget is counted in bytes and usage is reported in tokens; a token is
/// estimated at four bytes so both units agree on one measurement.
fn estimated_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// The most tool calls a single turn may take before it must answer.
const MAX_TOOL_ROUNDS: usize = 8;

/// The most one tool output may contribute to the context, in bytes.
const TOOL_OUTPUT_BYTES: usize = 12_000;

/// The context reserved for one resized screen frame, in bytes. Only the latest
/// frame is kept, and it is charged to the budget that counts bytes.
const SCREEN_FRAME_BYTES: usize = 2048;

/// A tool output longer than this many bytes yields its place in the context
/// before the turn fails, so a long session keeps working instead of stalling.
const OMIT_TOOL_OUTPUT_ABOVE_BYTES: usize = 2000;

const OMITTED_TOOL_OUTPUT: &str = "[Previous tool output omitted to preserve context]";

/// Replaces older large tool outputs with a placeholder, keeping the round at
/// `keep_from` and everything after it intact. Returns the recomputed size of
/// the remaining tool context.
fn shed_older_tool_outputs(history: &mut [Arc<Message>], keep_from: usize) -> Result<usize> {
    for message in history.iter_mut().take(keep_from) {
        let Message::User { content } = Arc::make_mut(message) else {
            continue;
        };
        for result in content.iter_mut().filter_map(|part| match part {
            UserContent::ToolResult(result) => Some(result),
            _ => None,
        }) {
            if result.is_error {
                continue;
            }
            for item in &mut result.content {
                if let ToolResultContent::Text(text) = item
                    && text.text.len() > OMIT_TOOL_OUTPUT_ABOVE_BYTES
                {
                    text.text = OMITTED_TOOL_OUTPUT.to_owned();
                }
            }
        }
    }
    tool_context_of(history)
}

fn tool_context_of(history: &[Arc<Message>]) -> Result<usize> {
    let mut total = 0;
    for message in history {
        match message.as_ref() {
            Message::Assistant(assistant) if assistant.tool_calls().next().is_some() => {
                total += serde_json::to_vec(message.as_ref())?.len();
            }
            Message::User { content } => {
                for result in content.iter().filter_map(|part| match part {
                    UserContent::ToolResult(result) => Some(result),
                    _ => None,
                }) {
                    for item in &result.content {
                        if let ToolResultContent::Text(text) = item {
                            total += text.text.len() + 128;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(total)
}

pub(crate) fn provider_error(error: ProviderError) -> anyhow::Error {
    let status = match error {
        ProviderError::InvalidAuthentication(_) => Some(http::StatusCode::UNAUTHORIZED),
        ProviderError::ProviderResponse(response) => response.status,
        _ => None,
    };
    // Only the status reaches the log: the reply body can echo the request.
    tracing::warn!(status = ?status, "provider request failed");
    crate::error::status_error(status).into()
}

pub(super) fn validate_embeddings(
    vectors: &[Vec<f64>],
    count: usize,
    pinned: Option<usize>,
) -> Result<()> {
    let width = vectors.first().map_or(0, Vec::len);
    ensure!(
        count == vectors.len()
            && (1..=8192).contains(&width)
            && pinned.is_none_or(|n| n == width)
            && vectors
                .iter()
                .all(|v| v.len() == width && v.iter().all(|x| (*x as f32).is_finite())),
        "invalid embedding response"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_response_matches_input_count_and_space() {
        assert!(validate_embeddings(&[vec![1., 2.]], 1, Some(2)).is_ok());
        for (vectors, count, pinned) in [
            (vec![], 1, None),
            (vec![vec![1.], vec![2.]], 1, None),
            (vec![vec![1.]], 1, Some(2)),
            (vec![vec![]], 1, None),
            (vec![vec![1.], vec![1., 2.]], 2, None),
            (vec![vec![0.; 8193]], 1, None),
            (vec![vec![f64::MAX]], 1, None),
            (vec![vec![f64::NAN]], 1, None),
        ] {
            assert!(validate_embeddings(&vectors, count, pinned).is_err());
        }
    }
    use rig_core::message::{CallId, ToolName, ToolResult};

    fn tool_result(id: &str, text: String, is_error: bool) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::tool_results(vec![ToolResult {
            call: CallId::from_wire(id),
            name: ToolName::new("shell")?,
            content: vec![ToolResultContent::text(text)],
            is_error,
        }])))
    }

    fn only_text(message: &Message) -> String {
        message
            .results()
            .flat_map(|result| result.content.iter())
            .filter_map(|item| match item {
                ToolResultContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .next()
            .unwrap_or_default()
    }

    #[test]
    fn truncation_counts_characters_not_utf8_bytes() {
        assert_eq!(truncate("あいうえお", 2), "あい");
        assert_eq!(truncate("あいうえお", 0), "");
        assert_eq!(truncate("あいうえお", 99), "あいうえお");
        assert_eq!(truncate("abcdef", 3), "abc");
    }

    #[test]
    fn older_large_tool_outputs_are_cleared_and_the_latest_round_kept() -> Result<()> {
        let mut history = vec![
            Arc::new(Message::system("system")),
            tool_result("call-1", "あ".repeat(5000), false)?,
            Arc::new(Message::assistant("working")),
            tool_result("call-2", "い".repeat(5000), false)?,
            tool_result("call-3", "え".repeat(5000), true)?,
        ];
        let before = tool_context_of(&history)?;
        let after = shed_older_tool_outputs(&mut history, 3)?;
        assert!(after < before);
        assert_eq!(only_text(&history[1]), OMITTED_TOOL_OUTPUT);
        assert_eq!(only_text(&history[3]).chars().count(), 5000);
        assert_eq!(only_text(&history[4]).chars().count(), 5000);
        assert_eq!(
            after,
            tool_context_of(&history)?,
            "the returned size must match the pruned history"
        );
        Ok(())
    }

    #[test]
    fn short_and_error_outputs_are_left_alone() -> Result<()> {
        let mut history = vec![
            tool_result("call-1", "short".into(), false)?,
            tool_result("call-2", "x".repeat(4000), true)?,
        ];
        let before = tool_context_of(&history)?;
        let after = shed_older_tool_outputs(&mut history, 2)?;
        assert_eq!(only_text(&history[0]), "short");
        assert_eq!(only_text(&history[1]).chars().count(), 4000);
        assert_eq!(after, before);
        Ok(())
    }
}
