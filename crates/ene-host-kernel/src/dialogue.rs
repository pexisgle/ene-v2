//! The `cascade` text dialogue: one companion answering one utterance.
//!
//! A turn is a plan fixed before any IO, a prompt assembled from the four
//! layers, a streamed reply split by [`ExpressionParser`], a bounded internal
//! tool loop, and one stored message. A failure before anything was heard
//! retracts the person's message so they can try again.

use crate::{
    KernelInner,
    clock::now_iso8601,
    error::{KernelError, KernelResult},
    models::{LanguageCall, SLOT_LANGUAGE, SLOT_QUICK_REPLY},
    prompt::{DialoguePrompt, PresenceView, PromptContext, build_dialogue_messages},
    state::{ActiveTurn, DeltaPhase, KernelEvent, TurnFailure, TurnPhase},
};
use ene_domain::{
    expression::{ExpressionParser, ParsedChunk},
    id::{ClientId, CompanionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{CallScope, CallTarget, FrozenCall},
    speech::SpeechGuide,
    types::{BodyCatalog, LocalizedText, ModelPriority, Risk, ToolDef, ToolExposure},
};
use ene_plugin_abi::{
    hooks::{AfterToolInput, ToolCallOutput},
    host::LanguageDeltaSink,
    model::{ChatMessage, ChatRole, LanguageDelta, ModelToolCall},
};
use ene_store::timeline::{NewMessage, StoredMessage};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// How much raw history one turn is shown.
const HISTORY_MESSAGES: u32 = 40;
/// How many tool round trips a turn may take before it must answer.
const MAX_TOOL_ROUNDS: u32 = 8;
/// The output ceiling of one reply.
const MAX_TOKENS: u32 = 1024;
/// How long a QuickReply may take to its first token before it is skipped.
const QUICK_REPLY_TTFT_MS: u64 = 1_500;
/// The output ceiling of a QuickReply.
const QUICK_REPLY_TOKENS: u32 = 96;
/// The handoff note the main reply gets after a QuickReply spoke.
const QUICK_REPLY_HANDOFF: &str = "直前に短く即応しました。同じ相槌は繰り返さず、続きの本回答だけを\
                                   返してください。追記が要らないときは <silent/> だけで終えてかまいません。";
/// The built-in past-conversation search the head always keeps.
const SESSION_SEARCH: &str = "session_search";

/// One turn, fixed before any IO starts.
#[derive(Clone, Debug)]
pub(crate) struct TurnPlan {
    pub companion_id: CompanionId,
    pub client_id: ClientId,
    pub presence_epoch: u64,
    pub utterance_id: UtteranceId,
    pub user_message_id: MessageId,
    pub user_message_seq: i64,
    pub text: String,
    pub local_only: bool,
}

/// What the prompt, the parser and the tools are built from.
struct PreparedTurn {
    companion: ene_store::companions::StoredCompanion,
    summary: Option<String>,
    timeline: Vec<StoredMessage>,
    body: BodyCatalog,
    speech: SpeechGuide,
    audio_output: bool,
    /// Whether another companion watches the same presence, so replies may be
    /// labelled with a speaker name.
    shared_presence: bool,
    tools: Vec<ToolDef>,
    static_prefixes: Vec<(PluginId, String)>,
    dynamic_tails: Vec<(PluginId, String)>,
}

/// What one reply has produced so far.
struct StreamState {
    parser: ExpressionParser,
    display: String,
    emitted: bool,
}

/// One internal tool call, kept for the stored message.
struct ToolRun {
    name: String,
    arguments: Value,
    output: String,
}

/// The fixed parts of one turn, shared by the steps that build and stream it.
struct TurnContext<'a> {
    plan: &'a TurnPlan,
    prepared: &'a PreparedTurn,
    state: &'a Arc<Mutex<StreamState>>,
    turn_id: &'a TurnId,
}

impl TurnContext<'_> {
    fn emitted(&self) -> bool {
        self.state.lock().emitted
    }

    fn spoken(&self) -> String {
        self.state.lock().display.clone()
    }
}

/// Runs one dialogue turn to its end.
pub(crate) async fn run_turn(
    inner: Arc<KernelInner>,
    plan: TurnPlan,
    turn_id: TurnId,
    cancel: CancellationToken,
) {
    let presence_epoch = plan.presence_epoch;
    let started = inner.with_state(|state| {
        state.begin_turn(ActiveTurn {
            turn_id: turn_id.clone(),
            companion_id: plan.companion_id.clone(),
            origin_utterance_id: Some(plan.utterance_id.clone()),
            origin_client_id: Some(plan.client_id.clone()),
            presence_epoch,
            phase: TurnPhase::Thinking,
            buffered_text: String::new(),
        })
    });
    inner.emit_all(started);

    let prepared = match prepare(&inner, &plan, &cancel).await {
        Ok(prepared) => prepared,
        Err(error) => {
            end_with(&inner, &plan, &turn_id, error, false, &cancel).await;
            return;
        }
    };
    let state = Arc::new(Mutex::new(StreamState {
        parser: parser_for(&prepared),
        display: String::new(),
        emitted: false,
    }));
    let context = TurnContext {
        plan: &plan,
        prepared: &prepared,
        state: &state,
        turn_id: &turn_id,
    };

    let quick_note = match quick_reply(&inner, &context, &cancel).await {
        Ok(note) => note,
        Err(error) => {
            end_with(&inner, &plan, &turn_id, error, context.emitted(), &cancel).await;
            return;
        }
    };
    let speaking = inner.with_state(|state| state.set_turn_phase(&turn_id, TurnPhase::Speaking));
    inner.emit_all(speaking);

    match stream_reply(&inner, &context, quick_note, &cancel).await {
        Ok(runs) => complete(inner, &context, runs).await,
        Err(error) => end_with(&inner, &plan, &turn_id, error, context.emitted(), &cancel).await,
    }
}

/// Reads everything one turn needs before the model is called.
async fn prepare(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    cancel: &CancellationToken,
) -> KernelResult<PreparedTurn> {
    let companion = inner
        .store
        .get_companion(&plan.companion_id)
        .await?
        .ok_or_else(|| KernelError::not_found(format!("companion {}", plan.companion_id)))?;
    let (body, audio_output) = inner.with_state(|state| {
        let presence = state.presence_of(&plan.companion_id);
        (
            presence.map_or_else(BodyCatalog::default, |presence| presence.body.clone()),
            presence.is_some_and(|presence| presence.audio_output),
        )
    });
    let shared_presence = inner.with_state(|state| state.companions_on(&plan.client_id).len() > 1);
    let summary = inner
        .store
        .get_summary(&plan.companion_id)
        .await?
        .map(|record| record.summary_text);
    let timeline = inner
        .store
        .list_history(
            Some(&plan.companion_id),
            Some(plan.user_message_seq),
            None,
            HISTORY_MESSAGES,
        )
        .await?
        .messages;
    let input = ene_plugin_abi::hooks::BeforeTurnInput {
        companion_id: plan.companion_id.clone(),
        is_work_session: false,
        work_session_id: None,
        user_text: Some(plan.text.clone()),
        recent_summary: summary.clone(),
    };
    let (static_prefixes, dynamic_tails) = inner.plugins.run_before_turn(&input, cancel).await;
    Ok(PreparedTurn {
        companion,
        summary,
        timeline,
        body,
        speech: SpeechGuide::default(),
        audio_output,
        shared_presence,
        tools: head_tools(inner),
        static_prefixes,
        dynamic_tails,
    })
}

/// The tools the head keeps: the built-in search and the approved pinned ones.
fn head_tools(inner: &Arc<KernelInner>) -> Vec<ToolDef> {
    let mut tools = vec![session_search_tool()];
    tools.extend(
        inner
            .plugins
            .head_pinned_tools()
            .into_iter()
            .map(|(_, tool)| tool),
    );
    tools
}

fn session_search_tool() -> ToolDef {
    ToolDef {
        name: SESSION_SEARCH.to_owned(),
        title: LocalizedText::Plain("過去の会話を検索".to_owned()),
        description: "自分のタイムラインから過去のやり取りを全文検索します。数字や固有名詞を確かめたいときに使います。"
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["query"]
        }),
        exposure: ToolExposure::HeadPinned,
        risk: Risk::ReadOnly,
        command: false,
        external_io: false,
        timeout_ms: Some(3_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

/// The parser for one reply, with the body the presence can show.
///
/// The self-name strip is armed only in a shared presence: there the history is
/// labelled `[name]: ...`, so a reply may copy the label, while the strip holds
/// the first `[` until it resolves and would eat a reply that opens with a
/// `[[expr:...]]` tag. Alone, no reply is ever labelled, so nothing is armed.
fn parser_for(prepared: &PreparedTurn) -> ExpressionParser {
    let catalog = (!prepared.body.is_empty()).then(|| prepared.body.clone());
    let self_name = prepared
        .shared_presence
        .then(|| prepared.companion.profile.name.clone());
    ExpressionParser::new(catalog, Some(prepared.speech.clone()), self_name)
}

fn dialogue_prompt<'a>(
    plan: &'a TurnPlan,
    prepared: &'a PreparedTurn,
    now: &'a str,
) -> DialoguePrompt<'a> {
    DialoguePrompt {
        companion_id: &plan.companion_id,
        profile: &prepared.companion.profile,
        presence: PresenceView {
            body: &prepared.body,
            speech: &prepared.speech,
            audio_output: prepared.audio_output,
        },
        user_name: "ユーザー",
        now,
        summary: prepared.summary.as_deref(),
        timeline: &prepared.timeline,
    }
}

fn prompt_context<'a>(
    prepared: &'a PreparedTurn,
    quick_reply_note: Option<&'a str>,
) -> PromptContext<'a> {
    PromptContext {
        static_prefixes: &prepared.static_prefixes,
        dynamic_tails: &prepared.dynamic_tails,
        quick_reply_note,
    }
}

/// One reply's stream, split as it arrives and passed on as it is heard.
struct TurnSink {
    inner: Arc<KernelInner>,
    state: Arc<Mutex<StreamState>>,
    turn_id: TurnId,
    companion_id: CompanionId,
    phase: DeltaPhase,
    audio_output: bool,
    first_text: Option<Arc<Semaphore>>,
    seen_text: AtomicBool,
}

impl LanguageDeltaSink for TurnSink {
    fn on_delta(&self, delta: LanguageDelta) {
        let LanguageDelta::Text { text } = delta else {
            return;
        };
        if !text.is_empty()
            && !self.seen_text.swap(true, Ordering::SeqCst)
            && let Some(first) = &self.first_text
        {
            first.add_permits(1);
        }
        let chunk = self.state.lock().parser.push(&text);
        self.publish(chunk);
    }
}

impl TurnSink {
    fn publish(&self, chunk: ParsedChunk) {
        if !chunk.display.is_empty() {
            {
                let mut state = self.state.lock();
                state.display.push_str(&chunk.display);
                state.emitted = true;
            }
            let turn_id = self.turn_id.clone();
            let text = chunk.display.clone();
            self.inner
                .with_state(|state| state.buffer_turn_text(&turn_id, &text));
            self.inner.emit(KernelEvent::TurnDelta {
                companion_id: self.companion_id.clone(),
                turn_id: self.turn_id.clone(),
                phase: self.phase,
                text: chunk.display,
            });
        }
        if !chunk.expressions.is_empty() && !self.audio_output {
            self.inner.emit(KernelEvent::TurnExpression {
                companion_id: self.companion_id.clone(),
                turn_id: self.turn_id.clone(),
                expressions: chunk.expressions,
            });
        }
    }

    /// Takes whatever the parser still holds at the end of the reply.
    fn flush(&self) {
        let tail = self.state.lock().parser.finish();
        self.publish(tail);
    }

    /// Whether the provider streamed anything in the round that just ended.
    fn take_streamed(&self) -> bool {
        self.seen_text.swap(false, Ordering::SeqCst)
    }
}

/// Runs the optional QuickReply and answers the handoff note when it spoke.
async fn quick_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    cancel: &CancellationToken,
) -> KernelResult<Option<String>> {
    let plan = context.plan;
    if !inner
        .router
        .is_slot_configured(SLOT_QUICK_REPLY, Some(&plan.companion_id))
        .await?
    {
        return Ok(None);
    }
    let phase =
        inner.with_state(|state| state.set_turn_phase(context.turn_id, TurnPhase::QuickReply));
    inner.emit_all(phase);

    let first_text = Arc::new(Semaphore::new(0));
    let sink = Arc::new(TurnSink {
        inner: inner.clone(),
        state: context.state.clone(),
        turn_id: context.turn_id.clone(),
        companion_id: plan.companion_id.clone(),
        phase: DeltaPhase::QuickReply,
        audio_output: context.prepared.audio_output,
        first_text: Some(first_text.clone()),
        seen_text: AtomicBool::new(false),
    });
    let now = now_iso8601();
    let messages = build_dialogue_messages(
        &dialogue_prompt(plan, context.prepared, &now),
        &prompt_context(context.prepared, None),
        &plan.text,
    );
    let quick_cancel = cancel.child_token();
    let task_cancel = quick_cancel.clone();
    let router = inner.router.clone();
    let companion_id = plan.companion_id.clone();
    let local_only = plan.local_only;
    let request = tokio::spawn(async move {
        router
            .language(
                LanguageCall {
                    slot: SLOT_QUICK_REPLY,
                    companion_id: Some(&companion_id),
                    messages,
                    tools: Vec::new(),
                    max_tokens: Some(QUICK_REPLY_TOKENS),
                    priority: ModelPriority::Interactive,
                    local_only,
                    sink: Some(sink),
                },
                &task_cancel,
            )
            .await
    });
    let budget = tokio::time::sleep(std::time::Duration::from_millis(QUICK_REPLY_TTFT_MS));
    tokio::pin!(budget);
    let spoke = tokio::select! {
        permit = first_text.acquire() => permit.is_ok(),
        () = &mut budget => false,
    };
    if !spoke {
        // The first token came too late: the QuickReply is skipped entirely.
        quick_cancel.cancel();
        request.abort();
        return Ok(None);
    }
    match request.await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) if error.reason == ene_domain::types::ErrorReason::Timeout => {
            return Ok(None);
        }
        Ok(Err(error)) => return Err(error),
        Err(error) => {
            return Err(KernelError::internal(format!(
                "the quick reply was lost: {error}"
            )));
        }
    }
    if context.spoken().trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(QUICK_REPLY_HANDOFF.to_owned()))
}

/// Streams the reply, running internal tools until the model answers in words.
async fn stream_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    quick_note: Option<String>,
    cancel: &CancellationToken,
) -> KernelResult<Vec<ToolRun>> {
    let plan = context.plan;
    let prepared = context.prepared;
    let now = now_iso8601();
    let prompt = dialogue_prompt(plan, prepared, &now);
    let context_layers = prompt_context(prepared, quick_note.as_deref());
    let mut messages = build_dialogue_messages(&prompt, &context_layers, &plan.text);
    let sink = Arc::new(TurnSink {
        inner: inner.clone(),
        state: context.state.clone(),
        turn_id: context.turn_id.clone(),
        companion_id: plan.companion_id.clone(),
        phase: DeltaPhase::Main,
        audio_output: prepared.audio_output,
        first_text: None,
        seen_text: AtomicBool::new(false),
    });
    let mut runs = Vec::new();
    for round in 0..=MAX_TOOL_ROUNDS {
        let response = inner
            .router
            .language(
                LanguageCall {
                    slot: SLOT_LANGUAGE,
                    companion_id: Some(&plan.companion_id),
                    messages: messages.clone(),
                    tools: prepared.tools.clone(),
                    max_tokens: Some(MAX_TOKENS),
                    priority: ModelPriority::Interactive,
                    local_only: plan.local_only,
                    sink: Some(sink.clone()),
                },
                cancel,
            )
            .await?;
        if !sink.take_streamed() && !response.text.is_empty() {
            sink.on_delta(LanguageDelta::Text {
                text: response.text.clone(),
            });
        }
        if response.tool_calls.is_empty() {
            break;
        }
        if round == MAX_TOOL_ROUNDS {
            messages.push(user_note(
                "道具の往復はここまでです。やったことと残っていることを、確かめた範囲だけで答えてください。",
            ));
            break;
        }
        messages.push(ChatMessage {
            role: ChatRole::Assistant,
            text: context.spoken(),
            blob_ids: Vec::new(),
            tool_calls: response.tool_calls.clone(),
            tool_call_id: None,
        });
        for call in &response.tool_calls {
            let output = run_tool(inner, context, call, cancel).await;
            runs.push(ToolRun {
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                output: output.text.clone(),
            });
            messages.push(ChatMessage {
                role: ChatRole::Tool,
                text: output.text,
                blob_ids: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: Some(call.id.clone()),
            });
        }
    }
    sink.flush();
    Ok(runs)
}

fn user_note(text: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::User,
        text: text.to_owned(),
        blob_ids: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

/// Runs one internal tool call and audits it.
async fn run_tool(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ModelToolCall,
    cancel: &CancellationToken,
) -> ToolCallOutput {
    let started = std::time::Instant::now();
    let scope = CallScope::DialogueTurn {
        turn_id: context.turn_id.clone(),
    };
    let pinned = context
        .prepared
        .tools
        .iter()
        .any(|tool| tool.name == call.name);
    let (target, outcome) = if call.name == SESSION_SEARCH {
        let output = match session_search(inner, context.plan, &call.arguments).await {
            Ok(text) => ToolCallOutput {
                text,
                is_error: false,
                blob_ids: Vec::new(),
            },
            Err(error) => failed(&error),
        };
        (CallTarget::Core, output)
    } else if pinned {
        match inner
            .plugins
            .call_tool(
                &call.name,
                call.arguments.clone(),
                Some(scope.clone()),
                cancel,
            )
            .await
        {
            Ok((plugin_id, output)) => (CallTarget::Plugin { plugin_id }, output),
            Err(error) => (CallTarget::Core, failed(&error)),
        }
    } else {
        let error =
            KernelError::not_found(format!("`{}` is not a tool the head may call", call.name));
        (CallTarget::Core, failed(&error))
    };
    let frozen = FrozenCall::new(target, call.name.clone(), call.arguments.clone(), scope);
    inner
        .plugins
        .run_after_tool(
            &AfterToolInput {
                call: frozen,
                succeeded: !outcome.is_error,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                summary: Some(outcome.text.chars().take(200).collect()),
            },
            cancel,
        )
        .await;
    outcome
}

fn failed(error: &KernelError) -> ToolCallOutput {
    ToolCallOutput {
        text: error.message.clone(),
        is_error: true,
        blob_ids: Vec::new(),
    }
}

/// Searches this companion's own timeline.
async fn session_search(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    arguments: &Value,
) -> KernelResult<String> {
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| KernelError::invalid("query", "`session_search` needs a query"))?;
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(5, |limit| u32::try_from(limit).unwrap_or(5));
    let hits = inner
        .store
        .search_companion_history(&plan.companion_id, query, limit)
        .await?;
    if hits.is_empty() {
        return Ok(format!(
            "「{query}」に触れた過去の発言は見つかりませんでした。"
        ));
    }
    Ok(hits
        .into_iter()
        .map(|hit| format!("{} {}: {}", hit.created_at, hit.speaker_name, hit.text))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Saves the reply, tells the clients, and lets compaction run behind it.
async fn complete(inner: Arc<KernelInner>, context: &TurnContext<'_>, runs: Vec<ToolRun>) {
    let (text, silent) = {
        let state = context.state.lock();
        (state.display.clone(), state.parser.is_silent())
    };
    if !silent && !text.trim().is_empty() {
        match save_reply(&inner, context, &text, &runs).await {
            Ok(message) => inner.emit(KernelEvent::ChatMessage { message }),
            Err(error) => tracing::warn!(%error, "the reply was not saved"),
        }
    }
    inner.emit(KernelEvent::TurnState {
        companion_id: context.plan.companion_id.clone(),
        turn_id: context.turn_id.clone(),
        phase: TurnPhase::Completed,
        failure: None,
    });
    inner.finish_turn(context.turn_id);
    crate::compact::spawn_if_needed(inner, context.plan.companion_id.clone());
}

async fn save_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    text: &str,
    runs: &[ToolRun],
) -> KernelResult<StoredMessage> {
    let plan = context.plan;
    let witnesses = inner.with_state(|state| state.companions_on(&plan.client_id));
    let internal_tool_json = (!runs.is_empty()).then(|| {
        json!(
            runs.iter()
                .map(|run| json!({
                    "name": run.name,
                    "arguments": run.arguments,
                    "output": run.output,
                }))
                .collect::<Vec<_>>()
        )
        .to_string()
    });
    let message = NewMessage {
        id: MessageId::new_uuid(),
        speaker_kind: ene_domain::types::SpeakerKind::Companion,
        companion_id: Some(plan.companion_id.clone()),
        speaker_name: context.prepared.companion.profile.name.clone(),
        turn_id: Some(context.turn_id.clone()),
        origin_utterance_id: Some(plan.utterance_id.clone()),
        origin_client_id: Some(plan.client_id.clone()),
        text: text.to_owned(),
        internal_tool_json,
        created_at: now_iso8601(),
    };
    Ok(inner.store.append_message(&message, &witnesses).await?)
}

/// Reports the end of a turn that did not complete: stopped or failed.
async fn end_with(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    error: KernelError,
    emitted: bool,
    cancel: &CancellationToken,
) {
    if cancel.is_cancelled() {
        inner.emit(KernelEvent::TurnState {
            companion_id: plan.companion_id.clone(),
            turn_id: turn_id.clone(),
            phase: TurnPhase::Stopped,
            failure: None,
        });
        inner.finish_turn(turn_id);
    } else {
        fail(inner, plan, turn_id, error, emitted).await;
    }
}

/// Ends a turn that could not answer, retracting what was never heard.
async fn fail(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    error: KernelError,
    emitted: bool,
) {
    let mut retracted_text = None;
    if !emitted {
        // Nothing was heard, so the message is taken back out of the timeline
        // and the client puts the text back in the input box.
        match inner
            .store
            .forget_messages(
                &plan.companion_id,
                std::slice::from_ref(&plan.user_message_id),
                &now_iso8601(),
            )
            .await
        {
            Ok(_) => retracted_text = Some(plan.text.clone()),
            Err(failure) => {
                tracing::warn!(%failure, "the unanswered message was not retracted");
            }
        }
    }
    tracing::warn!(reason = %error, companion = %plan.companion_id, "the turn failed");
    inner.emit(KernelEvent::TurnState {
        companion_id: plan.companion_id.clone(),
        turn_id: turn_id.clone(),
        phase: TurnPhase::Failed,
        failure: Some(TurnFailure {
            reason: error.message,
            retracted_text,
        }),
    });
    inner.finish_turn(turn_id);
}
