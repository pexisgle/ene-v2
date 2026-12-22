use super::*;
use rig_core::error::ProviderError;
use std::{borrow::Cow, collections::HashSet};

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
    let offered: HashSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    // The history goes before the request's own prompt, which stays the last
    // message a wire reads as the turn's input.
    let mut history = vec![Arc::new(Message::system(prompt.system))];
    if !prompt.summary.is_empty() {
        history.push(Arc::new(Message::system(format!(
            "Previous conversation summary: {}",
            prompt.summary
        ))));
    }
    for message in prompt.history {
        history.extend(replayed(message, &offered).into_iter().map(Arc::new));
    }
    request.chat_history.splice(0..0, history);
    request.tools = tools.into_iter().map(Arc::new).collect();
    request.max_tokens = max_tokens;
    request
}

/// The messages one journal message replays as.
///
/// An action is the call the turn made followed by its result, which is what
/// the model read then: shown as the turn's own words instead, the companion's
/// past self appears to start work by saying so, and the next turn imitates it.
///
/// A call to a tool this request does not offer is left out, so a turn without
/// tools or a quick reply that never had `work` carries no call it could not
/// have made. Each action replayed whole keeps a call and its result together.
fn replayed(message: &ene_core::mind::Message, offered: &HashSet<&str>) -> Vec<Message> {
    match message.role {
        Role::User => vec![Message::user(&message.text)],
        Role::Assistant => vec![Message::assistant(&message.text)],
        Role::Trigger => vec![Message::user(format!("[Host event] {}", message.text))],
        Role::Action => action_messages(&message.text, offered),
    }
}

/// The call and the result an action message states, or nothing when it names a
/// tool the request does not offer or holds no call this history can replay.
fn action_messages(text: &str, offered: &HashSet<&str>) -> Vec<Message> {
    let Ok(action) = serde_json::from_str::<Action>(text) else {
        return Vec::new();
    };
    if !offered.contains(action.tool.as_str()) {
        return Vec::new();
    }
    let Ok(name) = ToolName::new(action.tool) else {
        return Vec::new();
    };
    let call = ToolCall::from_wire(
        action.call,
        ToolFunction::new(name, serde_json::Value::Object(action.arguments)),
    );
    let result = call.result(vec![ToolResultContent::text(&action.output)]);
    vec![
        Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(
            call,
        )])),
        Message::tool_results(vec![result]),
    ]
}

/// The tokens kept free for the provider's own framing of a request.
const PROMPT_RESERVE_TOKENS: usize = 512;

/// The prompt fitted to what `tools` leave of `budget`, with the tokens the
/// turn is estimated to read.
///
/// Tool definitions take their share of the same token budget the prompt is
/// fitted to, so they are weighed in tokens rather than in the bytes they
/// occupy. A prompt that still cannot fit is reported with the sizes that kept
/// it out; their content stays out of the log.
fn fit_with_tools<'a>(
    prompt: Prompt<'a>,
    tools: &[ToolDefinition],
    budget: usize,
) -> Result<(Prompt<'a>, usize)> {
    let tool_bytes = serde_json::to_vec(tools)?.len();
    let tool_tokens = estimated_tokens(tool_bytes);
    let room = budget.saturating_sub(tool_tokens.saturating_add(PROMPT_RESERVE_TOKENS));
    let fixed_tokens = prompt.fixed_tokens();
    let fitted = match prompt.fit(room) {
        Ok(fitted) => fitted,
        Err(error) => {
            tracing::warn!(
                budget,
                room,
                fixed_tokens,
                tool_tokens,
                tool_bytes,
                tools = tools.len(),
                "prompt does not fit the model context"
            );
            return Err(error);
        }
    };
    let estimated = fitted.estimated_tokens().saturating_add(tool_tokens);
    Ok((fitted, estimated))
}

/// What one turn asks its model for: the prompt it reads, the tools it may
/// call while answering, and the rounds it may call them in.
pub(crate) struct Ask<'a> {
    pub(crate) prompt: Prompt<'a>,
    pub(crate) tools: Vec<ToolDefinition>,
    pub(crate) rounds: usize,
}

impl Model {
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
        let budget = self.budget();
        let (prompt, estimated) = fit_with_tools(prompt, &tools, budget)?;
        Ok((
            initial_request(&prompt, tools, max_tokens, self.options()),
            estimated,
        ))
    }

    /// Streams one turn's answer, calling tools for at most `ask.rounds`
    /// rounds: a dialogue turn takes [`DIALOGUE_TOOL_ROUNDS`] and a work run
    /// [`WORK_TOOL_ROUNDS`].
    pub(crate) async fn respond<F, O, T>(
        &self,
        ask: Ask<'_>,
        cancel: &CancellationToken,
        progress: Option<tokio::sync::mpsc::Sender<Option<String>>>,
        mut invoke: F,
    ) -> Result<ModelReply>
    where
        F: FnMut(ToolCall) -> O,
        O: Future<Output = Result<T>>,
        T: Into<ToolOutput>,
    {
        let Ask {
            prompt,
            tools,
            rounds,
        } = ask;
        // The tool definitions take their share of the same token budget the
        // prompt is fitted to, so they are weighed in tokens before the fit.
        let budget = self.budget();
        let history_len = prompt.history.len();
        let (prompt, estimated) = fit_with_tools(prompt, &tools, budget)?;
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
        // The rounds this turn still has left to call a tool in.
        let mut left = rounds;
        let mut corrected = false;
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
                    if let Some(reply) = finish(
                        response,
                        &mut request,
                        usage,
                        progress.as_ref(),
                        &mut corrected,
                        left,
                    )
                    .await?
                    {
                        return Ok(reply);
                    }
                }
                StopReason::ToolUse => {
                    ensure!(left > 0, TOOL_ROUND_LIMIT);
                    left -= 1;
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
                            invoke(call.clone())
                                .await
                                .map_or_else(|error| tool_failure(call, &error).into(), Into::into)
                        } else {
                            String::from("Tool unavailable for this turn.").into()
                        };
                        // A long output keeps both of its ends, so what a tool
                        // writes last (the rows after a long value, an exit
                        // code) still reaches the model.
                        let (text, frame) = result_content(output, self.metadata.image_input);
                        let text = text.as_str();
                        tool_context += text.len() + 128;
                        let mut content = vec![ToolResultContent::text(text)];
                        if let Some(frame) = frame {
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
                    if left == 0 {
                        // The last round is spent: the model is given no tool
                        // to call, and is told so after the results it read.
                        request.tools.clear();
                        request
                            .chat_history
                            .push(Arc::new(Message::user(TOOL_ROUNDS_USED_UP_NOTE)));
                    }
                    let room = tool_room(self.budget(), image_message.is_some());
                    if tool_context > room {
                        tool_context = fit_tool_outputs(&mut request.chat_history, round, room)?;
                    }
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
        self.protocol.reply(self, request, progress).await
    }
}

/// The reply a turn ends on, or `None` when the model wrote its tool call out
/// as words instead: that answer is not kept, and the turn is asked again.
/// `rounds` is how many rounds the turn has left.
async fn finish(
    response: CompletionResponse,
    request: &mut CompletionRequest,
    usage: TurnUsage,
    progress: Option<&tokio::sync::mpsc::Sender<Option<String>>>,
    corrected: &mut bool,
    rounds: usize,
) -> Result<Option<ModelReply>> {
    let text = response.text();
    if !leaks_tool_call_markup(&text) {
        return Ok(Some(ModelReply { text, usage }));
    }
    // Only the fact and the size are logged, never the markup.
    tracing::warn!(len = text.len(), "the reply held a tool call as text");
    ask_again(request, progress, corrected, rounds).await?;
    Ok(None)
}

/// Asks the turn for the call the model wrote out as words instead.
///
/// Nothing of that reply is kept: what already reached a listener is
/// retracted, as it is when a reply turns out to be acting through a tool, and
/// only the note that asks for the call reaches the model. `rounds` is how many
/// rounds the turn has left. A turn may be asked once: a reply that comes back
/// as words again, or one with no round left to call in, ends the turn on
/// [`TOOL_CALL_AS_TEXT`].
async fn ask_again(
    request: &mut CompletionRequest,
    progress: Option<&tokio::sync::mpsc::Sender<Option<String>>>,
    corrected: &mut bool,
    rounds: usize,
) -> Result<()> {
    ensure!(
        !*corrected && rounds > 0 && !request.tools.is_empty(),
        TOOL_CALL_AS_TEXT
    );
    *corrected = true;
    if let Some(progress) = progress {
        let _cleared = progress.send(None).await;
    }
    request
        .chat_history
        .push(Arc::new(Message::user(TOOL_CALL_AS_TEXT_NOTE)));
    Ok(())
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
pub(crate) fn flush_due(text: &str, delta: &str, waited: Duration) -> bool {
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

/// What a tool result tells the model when the call returned a picture the model
/// is not given, so that nothing is dropped in silence.
const PICTURE_DROPPED: &str = "(a picture was returned but this model is not given pictures)";

/// What the model reads for a tool result: its text, with the one picture a call
/// may return kept for a model that reads pictures and named in the text for a
/// model that reads text alone.
///
/// Every tool returns its picture, whichever caller it belongs to; whether the
/// model is given it belongs here, with the loop that knows what the model reads.
fn result_content(output: ToolOutput, image_input: bool) -> (String, Option<ene_rpc::ScreenFrame>) {
    let mut text = shortened_output(&output.text).into_owned();
    let frame = match output.frame {
        Some(frame) if image_input => Some(frame),
        Some(_) => {
            text.push('\n');
            text.push_str(PICTURE_DROPPED);
            None
        }
        None => None,
    };
    (text, frame)
}

/// What the model reads when a tool call fails. A host refusal carries fixed
/// text that says what to do instead; any other failure stays generic, since
/// its chain may hold details the model should not repeat.
fn tool_failure(call: &ToolCall, error: &anyhow::Error) -> String {
    // An argument error can quote the arguments, so only fixed text is logged.
    let refusal = error
        .downcast_ref::<crate::error::ApiError>()
        .map(|error| error.1);
    tracing::warn!(
        tool = %call.function.name,
        reason = refusal.unwrap_or("internal"),
        "tool call failed"
    );
    crate::error::tool_failure(error)
}

pub(crate) fn truncate(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

/// Bytes converted to the tokens everything the budget weighs is measured in.
fn estimated_tokens(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// The tool rounds a dialogue turn may take before it must answer.
pub(crate) const DIALOGUE_TOOL_ROUNDS: usize = 8;

/// The tool rounds a work run may take: operating a window needs two rounds or
/// more per step, so a dialogue turn's eight would end a run after about three
/// of them. A run is bounded by its cancellation and by the context room too,
/// where older outputs already yield, so this only has to be generous.
pub(crate) const WORK_TOOL_ROUNDS: usize = 100;

/// The failures a tool turn ends with on its own, which a work report names.
pub(crate) const TOOL_ROUND_LIMIT: &str = "tool round limit reached";
pub(crate) const TOOL_CONTEXT_EXCEEDED: &str = "tool outputs exceed context";

/// The failure of a turn whose model would not call its tool: it wrote the
/// call out as words, twice, or had no round left to do it properly.
pub(crate) const TOOL_CALL_AS_TEXT: &str = "tool call written as text";

/// What the model reads when its own call came back as words, so the next
/// round goes through the tool interface or answers plainly.
const TOOL_CALL_AS_TEXT_NOTE: &str = "Your last message contained a tool call written as text. Call the tool through the tool interface, or answer in plain words.";

/// What the model reads when its last round is spent: the tools are gone, so
/// the turn ends with what the results it read actually say.
const TOOL_ROUNDS_USED_UP_NOTE: &str = "No tool round is left in this turn, and the tools are no longer available. Answer now in plain words: say what was done and what is left undone, and do not claim anything you could not confirm.";

/// The tokens a model writes when it renders a call instead of making one.
///
/// DeepSeek's older models spell their call tokens out in full: the bars and
/// the separator below, around the name of the call. The markup its
/// OpenAI-compatible gateway leaks is a tag built the same way.
const CALL_AS_TEXT_TOKENS: &[&str] = &[
    "<｜tool▁calls▁begin｜>",
    "<｜tool▁calls▁end｜>",
    "<｜tool▁call▁begin｜>",
    "<｜tool▁call▁end｜>",
];

/// The name a leaked call's tags carry. The run this covers wrote it plain,
/// between two bars on each side and with a space before the tag itself, and
/// the gateway's other copies put the tokenizer's separator around it: the
/// bars and spacing around the name are read by [`is_call_tag`], not here.
const CALL_AS_TEXT_MARKER: &str = "DSML";

/// The bars a marker is written between: the fullwidth bar DSML writes, its
/// ASCII form, and the box drawing bar a copy of it sometimes comes out as.
const CALL_BARS: &[char] = &['｜', '|', '│'];

/// The names a leaked call's tags carry, after the marker.
const CALL_TAG_NAMES: &[&str] = &[
    "invoke",
    "parameter",
    "calls",
    "tool_calls",
    "function",
    "arguments",
    "result",
];

/// The tags a model opens its reply with when it writes a call out as words
/// instead of making one.
const CALL_AS_TEXT_OPENERS: &[&str] = &["<tool_calls>", "<tool_call>", "<tool name="];

/// Whether `text` holds a tool call the model wrote as words instead of
/// calling the tool.
///
/// Only the shapes a leaked call takes count: one of the special tokens, a
/// tag that opens with `<`, reaches the marker through the bars and spacing
/// the gateway writes around it, and then names a part of a call, or a reply
/// that opens with one of [`CALL_AS_TEXT_OPENERS`] and so is that call from its
/// first word. A reply that merely mentions DSML or such a tag later in a
/// sentence says nothing here, so it answers as it stands.
pub(crate) fn leaks_tool_call_markup(text: &str) -> bool {
    let opening = text.trim_start();
    CALL_AS_TEXT_OPENERS
        .iter()
        .any(|opener| starts_with_ascii_case(opening, opener))
        || CALL_AS_TEXT_TOKENS.iter().any(|token| text.contains(token))
        || text
            .match_indices(CALL_AS_TEXT_MARKER)
            .any(|(index, _)| is_call_tag(text, index))
}

/// Whether `text` begins with `opener`, in any case; `opener` itself is ASCII.
fn starts_with_ascii_case(text: &str, opener: &str) -> bool {
    text.get(..opener.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(opener))
}

/// The bars, the separator some copies put around a tag's name, and plain
/// spacing: what may stand between a tag's `<` and its name, in however many
/// bars the copy was written with.
fn is_call_space(c: char) -> bool {
    CALL_BARS.contains(&c) || c == '▁' || c.is_whitespace()
}

/// Whether the marker at `index` is the name of a tag a leaked call is written
/// with: it follows a `<` or `</` and a bar, and names one of the tags a call
/// is made of.
fn is_call_tag(text: &str, index: usize) -> bool {
    // The tag opens with `<` or closes with `</`, then the bars and the marker.
    let before = text[..index].trim_end_matches(is_call_space);
    if !before.ends_with('<') && !before.ends_with("</") {
        return false;
    }
    let after = text[index + CALL_AS_TEXT_MARKER.len()..].trim_start_matches(is_call_space);
    CALL_TAG_NAMES.iter().any(|name| {
        after
            .get(..name.len())
            .is_some_and(|it| it.eq_ignore_ascii_case(name))
    })
}

/// The most one tool output may contribute to the context, in bytes.
const TOOL_OUTPUT_BYTES: usize = 12_000;

/// The share of [`TOOL_OUTPUT_BYTES`] a long output keeps from its head; the
/// rest of the room is the tail's.
const TOOL_OUTPUT_HEAD: usize = TOOL_OUTPUT_BYTES * 2 / 3;

/// What stands where the middle of a long tool output was left out. It says how
/// much it stands for, so the model knows what it did not read.
fn omitted_output_marker(bytes: usize) -> String {
    format!("\n[... {bytes} bytes omitted ...]\n")
}

/// `text` fitted to [`TOOL_OUTPUT_BYTES`], keeping both of its ends.
///
/// A tool that writes its answer in a fixed order (a window tree with the rows
/// after a long value, a command with its exit code on the last line) says
/// what matters at the end as often as at the start, so cutting only the head
/// off drops the part the model needs. The head keeps two thirds of the room,
/// the tail the rest, and a marker stands between them; both cuts fall on a
/// character boundary. Nothing is copied when the text already fits.
fn shortened_output(text: &str) -> Cow<'_, str> {
    if text.len() <= TOOL_OUTPUT_BYTES {
        return Cow::Borrowed(text);
    }
    let mut head_end = text.floor_char_boundary(TOOL_OUTPUT_HEAD);
    // The tail keeps its room whole: a cut that falls inside a character moves
    // away from the end, which only ever makes the tail a byte or two longer
    // than the room, and the loop below gives that back out of the head.
    let tail_start = text.floor_char_boundary(text.len() - (TOOL_OUTPUT_BYTES - TOOL_OUTPUT_HEAD));
    loop {
        let marker = omitted_output_marker(tail_start - head_end);
        let kept = head_end + marker.len() + (text.len() - tail_start);
        if kept <= TOOL_OUTPUT_BYTES {
            let mut fitted = String::with_capacity(kept);
            fitted.push_str(&text[..head_end]);
            fitted.push_str(&marker);
            fitted.push_str(&text[tail_start..]);
            return Cow::Owned(fitted);
        }
        // The marker takes its room out of the head, and the next round counts
        // it again. Each round keeps less than the one before and the sum fits
        // once the head is gone, so this ends.
        head_end = text.floor_char_boundary(head_end.saturating_sub(kept - TOOL_OUTPUT_BYTES));
    }
}

/// The context reserved for one resized screen frame, in tokens. Only the
/// latest frame is kept.
const SCREEN_FRAME_TOKENS: usize = 2048;

/// Tool output is measured in bytes against a budget in tokens. Three bytes a
/// token is exact for Japanese and errs safe for ASCII JSON, which runs closer
/// to four, so every byte count weighed against the budget converts at this
/// rate.
const BYTES_PER_TOKEN: usize = 3;

const TRIMMED_TOOL_OUTPUT: &str = "\n[Output trimmed to fit the context]";

/// The bytes tool calls and their outputs may take: half the budget, less the
/// frame the latest screenshot keeps.
fn tool_room(budget: usize, frame: bool) -> usize {
    (budget / 2).saturating_sub(usize::from(frame) * SCREEN_FRAME_TOKENS) * BYTES_PER_TOKEN
}

/// Brings the tool context within `room` bytes: older large outputs yield
/// first, then the outputs of the round at `round` and after are cut from
/// their ends, so one long reply narrows the model's view instead of ending
/// the turn. Fails only when the calls themselves exceed the room.
fn fit_tool_outputs(history: &mut [Arc<Message>], round: usize, room: usize) -> Result<usize> {
    let total = shed_older_tool_outputs(history, round)?;
    let mut excess = total.saturating_sub(room);
    for message in history.iter_mut().skip(round) {
        if excess == 0 {
            break;
        }
        let Message::User { content } = Arc::make_mut(message) else {
            continue;
        };
        for part in content.iter_mut() {
            let UserContent::ToolResult(result) = part else {
                continue;
            };
            for item in &mut result.content {
                let ToolResultContent::Text(text) = item else {
                    continue;
                };
                if excess == 0 || text.text.len() <= TRIMMED_TOOL_OUTPUT.len() {
                    continue;
                }
                let keep = text.text.floor_char_boundary(
                    text.text
                        .len()
                        .saturating_sub(excess + TRIMMED_TOOL_OUTPUT.len()),
                );
                let before = text.text.len();
                text.text.truncate(keep);
                text.text.push_str(TRIMMED_TOOL_OUTPUT);
                excess = excess.saturating_sub(before.saturating_sub(text.text.len()));
            }
        }
    }
    let total = tool_context_of(history)?;
    if total > room {
        // Sizes only: the outputs themselves stay out of the log.
        tracing::warn!(total, room, "tool calls exceed the context left for them");
    }
    ensure!(total <= room, TOOL_CONTEXT_EXCEEDED);
    Ok(total)
}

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
    // The kind tells a refused connection from a bad reply without the reply.
    let kind = match &error {
        ProviderError::Http(_) => "transport",
        ProviderError::Json(_) | ProviderError::Response(_) => "unreadable reply",
        ProviderError::ProviderResponse(_) => "error reply",
        ProviderError::InvalidAuthentication(_) => "authentication",
        _ => "other",
    };
    let status = match error {
        ProviderError::InvalidAuthentication(_) => Some(http::StatusCode::UNAUTHORIZED),
        ProviderError::ProviderResponse(response) => response.status,
        _ => None,
    };
    // Only the status reaches the log: the reply body can echo the request.
    tracing::warn!(status = ?status, kind, "provider request failed");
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

    /// `text` with `|` for each fullwidth bar and `^` for the separator a
    /// tokenizer writes between the words of a token: neither is
    /// distinguishable in a source file.
    fn written(text: &str) -> String {
        text.replace('|', "\u{FF5C}").replace('^', "\u{2581}")
    }

    /// The answer the work model of the run this covers ended a turn with, as
    /// it wrote it: two bars on each side of the name, no separator, and a
    /// space before each tag.
    fn leaked_call() -> String {
        written(concat!(
            "<||DSML|| calls>\n",
            "<||DSML|| invoke name=\"device__plugin_computer-use_get_window_state\">\n",
            "<||DSML|| parameter name=\"pid\" string=\"false\">28444</||DSML|| parameter>\n",
            "</||DSML|| invoke>\n",
            "</||DSML|| calls>",
        ))
    }

    /// A call written as words is recognised in every shape the gateway's
    /// models write it, so the turn asks for the call it meant instead of
    /// ending on the markup.
    #[test]
    fn a_tool_call_written_as_words_is_recognised() {
        assert!(leaks_tool_call_markup(&leaked_call()));
        // The run's own text, spelled in code points: '<', two bars on each
        // side of the name, and a space before the tag. The fixture is that
        // text character for character, so neither can drift from the other.
        assert!(leaks_tool_call_markup(
            "<\u{FF5C}\u{FF5C}DSML\u{FF5C}\u{FF5C} calls>"
        ));
        assert!(leaked_call().starts_with("<\u{FF5C}\u{FF5C}DSML\u{FF5C}\u{FF5C} calls>"));
        // The variants: one bar on each side, the separator some copies keep,
        // the closing tag alone, and a tag whose name has no bar after it.
        for variant in [
            "<|DSML| calls>",
            "<|^DSML^| calls>",
            "<||^DSML|| calls>",
            "<|^DSML^|invoke name=\"click\" string=\"true\">x</|^DSML^|invoke>",
            "</|^DSML^| invoke>",
            "<||^DSML^|parameter name=\"keys\">[\"ctrl\",\"n\"]",
            "<^DSML^invoke name=\"click\">x</invoke>",
        ] {
            assert!(
                leaks_tool_call_markup(&written(variant)),
                "{variant} is a leaked call"
            );
        }
        // The tokens DeepSeek's older models write in place of a call.
        for token in [
            "<|tool^calls^begin|>",
            "<|tool^calls^end|>",
            "<|tool^call^begin|>",
            "<|tool^call^end|>",
        ] {
            assert!(
                leaks_tool_call_markup(&written(token)),
                "{token} is a leaked call"
            );
        }
        // A call rendered as a plain tag is the reply from its first word
        // whether or not the name is spelled in another case.
        for text in [
            "<tool_calls>\n{\"name\": \"device__work_ls\"}\n</tool_calls>",
            "  \n\t<tool_calls>\n</tool_calls>",
            "<tool_call>",
            "<TOOL_CALLS>",
            "<tool name=\"device__work_ls\">\n{\"path\": \".\"}\n</tool>",
            "\n<ToOl NaMe=\"device__work_ls\">",
        ] {
            assert!(leaks_tool_call_markup(text), "{text} is a leaked call");
        }
    }

    /// A reply that only talks about DSML, or that happens to hold a bar or the
    /// marker, is an answer: reading it as a leak would throw away what the
    /// model meant to say.
    #[test]
    fn ordinary_words_are_not_a_leaked_call() {
        for text in [
            written("DSML is how this gateway spells a tool call."),
            written("The DSML markup and the ^DSML marker are one family."),
            written("The log line mentions DSML and nothing else."),
            written("I could not reach the window; shall I try again?"),
            written("a | b, and < < , and 12345"),
            written("DSML| is a marker, |DSML too"),
            written("|DSML>invoke"),
            written("<DSML> says which format this is."),
            written("|DSML| invoke is what the markup calls it."),
            // A reply that mentions an opening tag in the middle of a sentence
            // is talking about it, not making a call with it.
            written("I left the call as <tool_calls> by mistake; shall I try again?"),
            written("The note reads: answer plainly, never <tool name=\"x\">."),
            written("書式は <tool_call> です。"),
        ] {
            assert!(!leaks_tool_call_markup(&text), "{text} is ordinary words");
        }
    }

    /// One tool definition whose JSON runs to about `bytes` bytes.
    fn tool_of_about(bytes: usize) -> Result<ToolDefinition> {
        Ok(ToolDefinition::new(
            ToolName::new("mcp__files_read")?,
            "a".repeat(bytes),
            serde_json::json!({}),
        ))
    }

    fn prompt_of<'a>(system: &'a str) -> Prompt<'a> {
        Prompt {
            system,
            summary: "",
            history: &[],
            dynamic: "",
            input: "brief",
        }
    }

    /// Definitions that cost more bytes than the budget has tokens still fit,
    /// because they are weighed in tokens like the rest of the prompt. Counting
    /// their bytes against a token budget refused every one of them.
    #[test]
    fn tool_definitions_are_weighed_in_tokens_and_not_in_bytes() -> Result<()> {
        let budget = 16_000;
        let system = "system ".repeat(200).trim_end().to_owned();
        let prompt = prompt_of(&system);
        let fixed = prompt.fixed_tokens();
        let tools = vec![tool_of_about(20_000)?];
        let bytes = serde_json::to_vec(&tools)?.len();
        assert!(
            bytes > budget,
            "the definitions cost more bytes than tokens"
        );
        assert!(
            budget.saturating_sub(bytes + PROMPT_RESERVE_TOKENS) < fixed,
            "weighing the definitions in bytes is what refused this prompt"
        );
        assert!(fixed + estimated_tokens(bytes) + PROMPT_RESERVE_TOKENS <= budget);

        let (fitted, estimated) = fit_with_tools(prompt, &tools, budget)?;
        assert_eq!(fitted.system, system);
        assert_eq!(estimated, fixed + estimated_tokens(bytes));
        Ok(())
    }

    /// Definitions whose tokens alone leave no room are still refused, and the
    /// report names the sizes rather than letting them through.
    #[test]
    fn tool_definitions_that_exceed_the_budget_in_tokens_still_fail() -> Result<()> {
        let budget = 16_000;
        let tools = vec![tool_of_about(60_000)?];
        let bytes = serde_json::to_vec(&tools)?.len();
        assert!(estimated_tokens(bytes) > budget);
        let error = fit_with_tools(prompt_of("system"), &tools, budget)
            .err()
            .context("definitions past the budget must fail")?;
        assert!(
            error.to_string().contains("input exceeds model context"),
            "{error}"
        );
        Ok(())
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
    fn a_latest_output_too_long_for_the_room_is_trimmed_not_fatal() -> Result<()> {
        let mut history = vec![
            Arc::new(Message::system("system")),
            tool_result("call-1", "a".repeat(5000), false)?,
            tool_result("call-2", "い".repeat(4000), false)?,
        ];
        let room = 3000;
        let after = fit_tool_outputs(&mut history, 2, room)?;
        assert!(after <= room);
        assert_eq!(after, tool_context_of(&history)?);
        assert_eq!(only_text(&history[1]), OMITTED_TOOL_OUTPUT);
        let latest = only_text(&history[2]);
        assert!(latest.starts_with('い') && latest.ends_with(TRIMMED_TOOL_OUTPUT));
        Ok(())
    }

    #[test]
    fn outputs_inside_the_room_are_kept_whole() -> Result<()> {
        let mut history = vec![tool_result("call-1", "x".repeat(1000), false)?];
        let before = tool_context_of(&history)?;
        assert_eq!(fit_tool_outputs(&mut history, 0, before)?, before);
        assert_eq!(only_text(&history[0]).len(), 1000);
        Ok(())
    }

    /// What a tool writes last (the rows after a long value, a command's exit
    /// code) says as much as what it writes first, so a long output keeps both
    /// ends and says how much it left out.
    #[test]
    fn a_long_output_keeps_both_of_its_ends_within_the_limit() {
        let text = format!("first row\n{}\nlast row", "a".repeat(30_000));
        let fitted = shortened_output(&text);
        assert!(fitted.len() <= TOOL_OUTPUT_BYTES, "{} bytes", fitted.len());
        assert!(fitted.starts_with("first row\n"));
        assert!(fitted.ends_with("\nlast row"));
        let (head, rest) = fitted.split_once("\n[... ").expect("the marker");
        let (count, tail) = rest
            .split_once(" bytes omitted ...]\n")
            .expect("the whole marker");
        let count: usize = count.parse().expect("the count the marker states");
        // The marker stands for exactly what is missing from the output.
        assert_eq!(head.len() + count + tail.len(), text.len());
        // The head keeps two thirds of the room and the tail the rest, less
        // what the marker takes out of the head, so neither end is a stub.
        assert!(head.len() >= TOOL_OUTPUT_HEAD - 64, "{} bytes", head.len());
        assert!(
            tail.len() >= TOOL_OUTPUT_BYTES / 3 - 8,
            "{} bytes",
            tail.len()
        );
    }

    /// Both cuts fall between characters, so Japanese text is never torn.
    #[test]
    fn cutting_a_long_output_falls_on_character_boundaries() {
        let text = "あ".repeat(20_000);
        let fitted = shortened_output(&text);
        assert!(fitted.len() <= TOOL_OUTPUT_BYTES, "{} bytes", fitted.len());
        let (head, rest) = fitted.split_once("\n[... ").expect("the marker");
        let (_, tail) = rest
            .split_once(" bytes omitted ...]\n")
            .expect("the whole marker");
        assert!(head.chars().all(|c| c == 'あ') && tail.chars().all(|c| c == 'あ'));
        assert!(head.len().is_multiple_of('あ'.len_utf8()));
        assert!(tail.len().is_multiple_of('あ'.len_utf8()));
    }

    /// An output that fits is handed on as it is, without a copy or a marker.
    #[test]
    fn an_output_that_fits_is_left_alone() {
        let text = "row あ\nsecond row";
        assert!(matches!(shortened_output(text), Cow::Borrowed(_)));
        assert_eq!(shortened_output(text), text);
        // Exactly the limit still fits.
        let at_limit = "a".repeat(TOOL_OUTPUT_BYTES);
        assert!(matches!(shortened_output(&at_limit), Cow::Borrowed(_)));
        // One byte more does not.
        let over = "a".repeat(TOOL_OUTPUT_BYTES + 1);
        assert!(matches!(shortened_output(&over), Cow::Owned(_)));
        assert!(shortened_output(&over).len() <= TOOL_OUTPUT_BYTES);
    }

    #[test]
    fn the_tool_room_is_counted_in_tokens_and_leaves_a_frame_its_share() {
        // An 8192-token local model keeps a 7168-token budget; a screenshot
        // and a window list must both fit in it.
        assert_eq!(tool_room(7168, false), 3584 * BYTES_PER_TOKEN);
        assert_eq!(
            tool_room(7168, true),
            (3584 - SCREEN_FRAME_TOKENS) * BYTES_PER_TOKEN
        );
        assert_eq!(tool_room(1000, true), 0);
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

#[cfg(test)]
mod rounds {
    use super::*;
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// What one call of the turn's tool writes, which a request is read for.
    const LOOKED_UP: &str = "one tab is open";

    /// One answer of the scripted gateway: the assistant message it states and
    /// how its reply finished.
    fn answered(message: &Value, finish: &str) -> Value {
        json!({
            "id": "fixture",
            "object": "chat.completion",
            "created": 1,
            "model": "fixture",
            "choices": [{"index": 0, "finish_reason": finish, "message": message}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })
    }

    /// An answer that calls the one tool the turn offers.
    fn calling() -> Value {
        answered(
            &json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "call-1",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}
            }]}),
            "tool_calls",
        )
    }

    /// An answer in plain words.
    fn saying(text: &str) -> Value {
        answered(&json!({"role": "assistant", "content": text}), "stop")
    }

    /// A gateway answering a script: the n-th request gets the n-th answer and
    /// every request after the script gets its last one. It keeps each request
    /// body as the model was sent it.
    struct Gateway {
        answers: Vec<Value>,
        asked: AtomicUsize,
        requests: parking_lot::Mutex<Vec<Value>>,
    }

    impl Gateway {
        fn new(answers: &[Value]) -> Arc<Self> {
            Arc::new(Self {
                answers: answers.to_vec(),
                asked: AtomicUsize::new(0),
                requests: parking_lot::Mutex::new(Vec::new()),
            })
        }

        fn next(&self) -> Value {
            let index = self.asked.fetch_add(1, Ordering::SeqCst);
            self.answers[index.min(self.answers.len() - 1)].clone()
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }

        fn requests(&self) -> Vec<Value> {
            self.requests.lock().clone()
        }
    }

    /// Serves `gateway` on loopback and answers its base URL and its task.
    async fn serve(gateway: Arc<Gateway>) -> Result<(String, tokio::task::JoinHandle<()>)> {
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(request): Json<Value>| {
                let gateway = Arc::clone(&gateway);
                async move {
                    gateway.requests.lock().push(request);
                    Json(gateway.next())
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _served: std::io::Result<()> = axum::serve(listener, router).await;
        });
        Ok((base, server))
    }

    /// A work model reached on the gateway at `base`.
    async fn work_model(base: &str) -> Result<Model> {
        let state = tempfile::tempdir()?;
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
        let models = Models::new(db, state.path().to_owned())?;
        models
            .model(
                ModelSelection {
                    role: ModelRole::Work.into(),
                    connection_id: "harbor".into(),
                    model: "fixture".into(),
                    ..Default::default()
                },
                Connection {
                    id: "harbor".into(),
                    revision: 1,
                    kind: ProviderKind::Model.into(),
                    adapter: "openai-compatible".into(),
                    endpoint: format!("{base}/v1"),
                    enabled: true,
                    ..Default::default()
                },
            )
            .await
    }

    /// The turn's prompt.
    fn prompt() -> Prompt<'static> {
        Prompt {
            system: "be terse",
            summary: "",
            history: &[],
            dynamic: "",
            input: "list the tabs",
        }
    }

    /// The one tool the turn offers.
    fn tools() -> Result<Vec<ToolDefinition>> {
        Ok(vec![ToolDefinition::new(
            ToolName::new("lookup")?,
            "Look something up.",
            json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
        )])
    }

    /// One turn of the given model, calling the tool `lookup` for as many
    /// rounds as the script asks for.
    async fn responded(model: &Model, rounds: usize) -> Result<ModelReply> {
        model
            .respond(
                Ask {
                    prompt: prompt(),
                    tools: tools()?,
                    rounds,
                },
                &CancellationToken::new(),
                None,
                |_call| async { Ok::<_, anyhow::Error>(String::from(LOOKED_UP)) },
            )
            .await
    }

    /// A work run takes far more than a dialogue turn's eight rounds, so a run
    /// that needs eleven of them is not cut off and reported as done.
    #[tokio::test]
    async fn a_work_run_takes_more_rounds_than_a_dialogue_turn() -> Result<()> {
        let mut answers: Vec<Value> = (0..11).map(|_| calling()).collect();
        answers.push(saying("Two tabs are open."));
        let gateway = Gateway::new(&answers);
        let (base, server) = serve(gateway.clone()).await?;
        let model = work_model(&base).await?;
        let reply = responded(&model, WORK_TOOL_ROUNDS).await?;
        assert_eq!(reply.text, "Two tabs are open.");
        assert_eq!(gateway.asked(), 12);
        // The same script against a dialogue turn's rounds stops at the limit.
        let dialogue = Gateway::new(&[calling()]);
        let (base, server2) = serve(dialogue.clone()).await?;
        let model = work_model(&base).await?;
        let error = responded(&model, DIALOGUE_TOOL_ROUNDS)
            .await
            .err()
            .context("the dialogue limit must still hold")?;
        assert!(error.to_string().contains(TOOL_ROUND_LIMIT), "{error}");
        assert_eq!(dialogue.asked(), DIALOGUE_TOOL_ROUNDS + 1);
        server.abort();
        server2.abort();
        Ok(())
    }

    /// The request after the last round carries no tool, and ends with the note
    /// that tells the model to answer in plain words.
    #[tokio::test]
    async fn the_request_after_the_last_round_has_no_tools_and_ends_with_the_note() -> Result<()> {
        let mut answers: Vec<Value> = (0..8).map(|_| calling()).collect();
        answers.push(saying("Opened one tab."));
        let gateway = Gateway::new(&answers);
        let (base, server) = serve(gateway.clone()).await?;
        let model = work_model(&base).await?;
        let reply = responded(&model, DIALOGUE_TOOL_ROUNDS).await?;
        assert_eq!(reply.text, "Opened one tab.");
        let requests = gateway.requests();
        assert_eq!(requests.len(), DIALOGUE_TOOL_ROUNDS + 1);
        // The round before the last one still offered the tool.
        assert_eq!(
            requests[DIALOGUE_TOOL_ROUNDS - 1]["tools"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        let last = &requests[DIALOGUE_TOOL_ROUNDS];
        assert!(
            last["tools"].as_array().is_none_or(Vec::is_empty),
            "the last round offers no tool: {}",
            last["tools"]
        );
        let messages = last["messages"]
            .as_array()
            .context("the request's messages")?;
        // Everything the last request says, in the order the model reads it.
        let spoken: Vec<&str> = messages
            .iter()
            .flat_map(|message| match &message["content"] {
                Value::String(text) => vec![text.as_str()],
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        // The note is the last thing the model reads, after the output of the
        // call the last round ran.
        assert_eq!(spoken.last().copied(), Some(TOOL_ROUNDS_USED_UP_NOTE));
        assert!(
            spoken.iter().any(|text| text.contains(LOOKED_UP)),
            "the last round's output is read before the note: {spoken:?}"
        );
        server.abort();
        Ok(())
    }

    /// A reply that writes a call out as words after the last round has no
    /// round left to make it in: the turn fails on that, so the markup never
    /// becomes the report of work that did not happen.
    #[tokio::test]
    async fn a_call_written_as_text_after_the_last_round_fails_the_turn() -> Result<()> {
        let mut answers: Vec<Value> = (0..8).map(|_| calling()).collect();
        answers.push(saying(
            "<tool_calls>\n{\"name\": \"lookup\"}\n</tool_calls>",
        ));
        let gateway = Gateway::new(&answers);
        let (base, server) = serve(gateway).await?;
        let model = work_model(&base).await?;
        let error = responded(&model, DIALOGUE_TOOL_ROUNDS)
            .await
            .err()
            .context("a call written as text with no round left must fail")?;
        assert!(error.to_string().contains(TOOL_CALL_AS_TEXT), "{error}");
        server.abort();
        Ok(())
    }
}

#[cfg(test)]
mod picture_tests {
    use super::*;

    fn picture() -> ene_rpc::ScreenFrame {
        ene_rpc::ScreenFrame {
            id: "9b6f3f6e-0000-4000-8000-000000000000".into(),
            jpeg: vec![1, 2, 3],
            width: 4,
            height: 4,
            ..Default::default()
        }
    }

    /// A picture a call returned reaches a model that reads pictures, whichever
    /// caller made the call, and a model that reads text alone is told that one
    /// was returned instead of losing it in silence.
    #[test]
    fn a_picture_is_kept_for_a_model_that_reads_one_and_named_for_a_model_that_does_not() {
        let text = || ToolOutput {
            text: r#"{"text":"the screen"}"#.into(),
            frame: Some(picture()),
        };
        let (kept, frame) = result_content(text(), true);
        assert_eq!(kept, r#"{"text":"the screen"}"#);
        assert!(frame.is_some());
        let (named, frame) = result_content(text(), false);
        assert!(frame.is_none());
        assert_eq!(
            named,
            format!("{}\n{PICTURE_DROPPED}", r#"{"text":"the screen"}"#)
        );
        // A result without a picture is the text alone, whichever the model
        // reads.
        for image_input in [true, false] {
            let plain = ToolOutput {
                text: r#"{"text":"the screen"}"#.into(),
                frame: None,
            };
            let (text, frame) = result_content(plain, image_input);
            assert_eq!(text, r#"{"text":"the screen"}"#);
            assert!(frame.is_none());
        }
    }
}
