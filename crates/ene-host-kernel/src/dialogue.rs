//! The `cascade` text dialogue: one companion answering one utterance.
//!
//! A turn is a plan fixed before any IO, a prompt assembled from the four
//! layers, a streamed reply split by [`ExpressionParser`], a bounded internal
//! tool loop, and one stored message. Everything sent to the model and
//! everything it answered is recorded as `turn_steps`, so the next turn sends
//! the same prefix back with its reasoning intact instead of rebuilding it. A
//! failure before anything was heard retracts the person's trailing message so
//! they can try again.

use crate::{
    KernelInner,
    clock::now_iso8601,
    error::{KernelError, KernelResult},
    models::{LanguageCall, ResolvedModel, SLOT_LANGUAGE, SLOT_QUICK_REPLY},
    plugins::BeforeToolDecision,
    prompt::{DialoguePrompt, PresenceView, PromptContext, USER_NAME, build_dialogue_messages},
    state::{DeltaPhase, KernelEvent, TurnFailure, TurnPhase},
};
use ene_domain::{
    expression::{ExpressionParser, ParsedChunk},
    id::{ClientId, CompanionId, MessageId, PluginId, TurnId, UtteranceId, WorkSessionId},
    safety::{CallScope, CallTarget, FrozenCall, ToolApprovalContext},
    speech::SpeechGuide,
    types::{
        BodyCatalog, LocalizedText, Modality, ModelPriority, Risk, SpeakerKind, ToolDef,
        ToolExposure, WorkOrigin,
    },
};
use ene_plugin_abi::{
    hooks::{AfterToolInput, ToolCallOutput},
    host::LanguageDeltaSink,
    model::{
        ChatImage, ChatMessage, ChatRole, LanguageDelta, LanguageResponse, MessagePart,
        ModelToolCall, ReasoningDepth, ToolChoice,
    },
};
use ene_store::{
    timeline::{NewMessage, StoredMessage},
    turns::{NewTurn, NewTurnStep, TurnRecord, TurnStepKind, TurnStepRecord},
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    sync::Semaphore,
    task::{JoinError, JoinHandle},
};
use tokio_util::sync::CancellationToken;

/// How much raw history one turn is shown when no turn was recorded yet.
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
/// The plugin id the loop's own notes are labelled with.
const KERNEL_NOTES: &str = "ene.kernel";

/// One turn, fixed before any IO starts.
#[derive(Clone, Debug)]
pub(crate) struct TurnPlan {
    pub companion_id: CompanionId,
    pub client_id: ClientId,
    pub presence_epoch: u64,
    pub utterance_id: UtteranceId,
    /// The person's own message, or nothing when something else woke the
    /// companion.
    pub said: Option<Arc<StoredMessage>>,
    /// The latest input as the model reads it, after the hooks.
    pub text: String,
    pub local_only: bool,
    /// The images of the stimulus, as their bytes.
    pub images: Vec<ChatImage>,
    /// The stimulus kind that caused the turn, as the turn record keeps it.
    pub cause_kind: String,
    /// The heading the answer is shown under, when the cause has one.
    pub cause_label: Option<String>,
    /// What the loop kept for this turn, added as one more `dynamic_tail`.
    pub notes: Vec<String>,
    /// This turn retries news the person already saw fail.
    pub redelivery: bool,
}

/// How one turn ended. The loop tells the clients, once it has applied what
/// this implies.
#[derive(Debug)]
pub(crate) struct TurnEnd {
    /// The phase the person is told about.
    pub phase: TurnPhase,
    /// Why it ended that way, when it failed.
    pub failure: Option<TurnFailure>,
    /// Anything was shown to the person.
    pub spoke: bool,
}

impl TurnEnd {
    /// A turn that ended without answering.
    fn stopped(spoke: bool) -> Self {
        Self {
            phase: TurnPhase::Stopped,
            failure: None,
            spoke,
        }
    }
}

/// What the prompt, the parser and the tools are built from.
struct PreparedTurn {
    companion: ene_store::companions::StoredCompanion,
    summary: Option<String>,
    timeline: Vec<StoredMessage>,
    /// The turns recorded since the last compaction, replayed verbatim.
    replay: Vec<ChatMessage>,
    /// The model this turn will speak with, so a recorded reply from another
    /// one is replayed without its foreign provider data.
    model: ResolvedModel,
    body: BodyCatalog,
    speech: SpeechGuide,
    audio_output: bool,
    /// Whether another companion watches the same presence, so replies may be
    /// labelled with a speaker name.
    shared_presence: bool,
    tools: Vec<ToolDef>,
    /// The plugin that owns each `head_pinned` tool, fixed before the turn so a
    /// tool call is frozen against the receiver the hooks will see.
    pinned_owners: BTreeMap<String, PluginId>,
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
    /// The token that stops this turn.
    cancel: &'a CancellationToken,
}

impl TurnContext<'_> {
    fn emitted(&self) -> bool {
        self.state.lock().emitted
    }

    fn spoken(&self) -> String {
        self.state.lock().display.clone()
    }

    /// Whether this turn was stopped, so its reply must not be kept.
    fn stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Runs one dialogue turn to its end. The loop has already reported it as
/// running, and tells the clients how it ended once this job resolves.
pub(crate) async fn run_turn(
    inner: Arc<KernelInner>,
    mut plan: TurnPlan,
    turn_id: TurnId,
    cancel: CancellationToken,
) -> TurnEnd {
    let said = plan.said.take();
    open_record(&inner, &plan, &turn_id).await;

    let prepared = match prepare(&inner, &plan, said.as_deref(), &cancel).await {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return end_unsaved(&inner, &turn_id, false).await,
        Err(error) => {
            return if cancel.is_cancelled() {
                end_unsaved(&inner, &turn_id, false).await
            } else {
                fail(&inner, &plan, &turn_id, said, error, false).await
            };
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
        cancel: &cancel,
    };

    let quick_note = match quick_reply(&inner, &context, &cancel).await {
        Ok(note) => note,
        Err(error) => return ended(&inner, &context, said, error).await,
    };
    let speaking = inner.with_state(|state| state.set_turn_phase(&turn_id, TurnPhase::Speaking));
    inner.emit_all(speaking);

    match stream_reply(&inner, &context, quick_note, &cancel).await {
        Ok(runs) => complete(inner, &context, runs).await,
        Err(error) => ended(&inner, &context, said, error).await,
    }
}

/// Writes the turn's own row before anything else, so a restart can tell what
/// was in flight.
async fn open_record(inner: &Arc<KernelInner>, plan: &TurnPlan, turn_id: &TurnId) {
    let turn = NewTurn {
        id: turn_id.clone(),
        companion_id: plan.companion_id.clone(),
        cause_kind: plan.cause_kind.clone(),
        cause_label: plan.cause_label.clone(),
        cause_text: Some(plan.text.clone()).filter(|text| !text.trim().is_empty()),
        utterance_id: Some(plan.utterance_id.clone()),
        client_id: Some(plan.client_id.clone()),
        state: phase_word(TurnPhase::Thinking).to_owned(),
        started_at: now_iso8601(),
    };
    if let Err(error) = inner.store.create_turn(&turn).await {
        tracing::warn!(%error, companion = %plan.companion_id, "the turn was not recorded");
    }
}

/// Closes the turn's row with what it became.
pub(crate) async fn close_record(
    inner: &Arc<KernelInner>,
    turn_id: &TurnId,
    phase: TurnPhase,
    reason: Option<&str>,
) {
    if let Err(error) = inner
        .store
        .finish_turn(turn_id, phase_word(phase), reason, &now_iso8601())
        .await
    {
        tracing::warn!(%error, "the turn record was not closed");
    }
}

/// The word the store keeps for one phase. `yielded` is written when a turn
/// stands aside for another companion instead of answering.
fn phase_word(phase: TurnPhase) -> &'static str {
    match phase {
        TurnPhase::QuickReply | TurnPhase::Thinking | TurnPhase::Speaking => "thinking",
        TurnPhase::Completed => "completed",
        TurnPhase::Stopped => "stopped",
        TurnPhase::Failed => "failed",
        TurnPhase::Yielded => "yielded",
    }
}

/// Appends one step of a turn, best effort: a lost step costs the reasoning of
/// a later turn, never the reply the person is waiting for.
async fn record_step(
    inner: &Arc<KernelInner>,
    turn_id: &TurnId,
    position: i64,
    kind: TurnStepKind,
    parts_json: String,
    model: Option<&ResolvedModel>,
) {
    let step = NewTurnStep {
        turn_id: turn_id.clone(),
        position,
        kind,
        parts_json,
        connection_id: model.map(|resolved| resolved.connection.id.clone()),
        model: model.map(|resolved| resolved.model_id.clone()),
    };
    if let Err(error) = inner.store.append_turn_step(&step).await {
        tracing::warn!(%error, "a turn step was not recorded");
    }
}

/// One step's JSON, or an empty list when it cannot be written.
fn step_json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".to_owned())
}

/// Reads everything one turn needs before the model is called. Answers nothing
/// when the person's words were erased while this turn waited.
async fn prepare(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    said: Option<&StoredMessage>,
    cancel: &CancellationToken,
) -> KernelResult<Option<PreparedTurn>> {
    if let Some(said) = said
        && inner.store.message_seq(&said.id).await?.is_none()
    {
        return Ok(None);
    }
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
    let summary_record = inner.store.get_summary(&plan.companion_id).await?;
    let summary = summary_record
        .as_ref()
        .map(|record| record.summary_text.clone());
    let mut timeline = inner
        .store
        .list_history(
            Some(&plan.companion_id),
            said.map(|said| said.seq),
            None,
            HISTORY_MESSAGES,
        )
        .await?
        .messages;
    if let Some(record) = &summary_record {
        // What the summary covers is read once, in the summary.
        timeline.retain(|message| message.seq > record.up_to_message_seq);
    }
    let model = inner
        .router
        .resolve_slot(
            SLOT_LANGUAGE,
            Some(&plan.companion_id),
            Modality::Language,
            plan.local_only,
        )
        .await?;
    let turns = inner
        .store
        .list_turns_with_steps(
            &plan.companion_id,
            summary_record
                .as_ref()
                .map(|record| record.updated_at.as_str()),
        )
        .await?;
    let replay = replay_messages(&turns, &model);
    let input = ene_plugin_abi::hooks::BeforeTurnInput {
        companion_id: plan.companion_id.clone(),
        is_work_session: false,
        work_session_id: None,
        user_text: said.is_some().then(|| plan.text.clone()),
        recent_summary: summary.clone(),
    };
    let (static_prefixes, mut dynamic_tails) = inner.plugins.run_before_turn(&input, cancel).await;
    if !plan.notes.is_empty() {
        // What the loop kept for this turn is neither the person's words nor a
        // plugin's, so it carries its own label.
        dynamic_tails.push((PluginId::from(KERNEL_NOTES), plan.notes.join("\n\n")));
    }
    let (tools, pinned_owners) = head_tools(inner);
    Ok(Some(PreparedTurn {
        companion,
        summary,
        timeline,
        replay,
        model,
        body,
        speech: SpeechGuide::default(),
        audio_output,
        shared_presence,
        tools,
        pinned_owners,
        static_prefixes,
        dynamic_tails,
    }))
}

/// The messages of one recorded turn as they were sent, so the provider sees
/// the same prefix and its own reasoning again.
///
/// Only the newest turn that answered is replayed: its input already holds every
/// earlier turn. A failed turn is skipped, because the message it was answering
/// was taken back out of the timeline and replaying its input would bring it
/// back. Parts written by another connection or model keep their readable text
/// but lose their `provider_data`, which only the provider that produced it may
/// read.
fn replay_messages(
    turns: &[(TurnRecord, Vec<TurnStepRecord>)],
    current: &ResolvedModel,
) -> Vec<ChatMessage> {
    let Some((_, steps)) = turns.iter().rev().find(|(turn, steps)| {
        turn.state != "failed"
            && steps.iter().any(|step| step.kind == TurnStepKind::Input)
            && steps.iter().any(|step| step.kind == TurnStepKind::Response)
    }) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for step in steps {
        let foreign = step.connection_id.as_ref() != Some(&current.connection.id)
            || step.model.as_deref() != Some(current.model_id.as_str());
        match step.kind {
            TurnStepKind::Input | TurnStepKind::ToolResult => {
                let Ok(mut decoded) = serde_json::from_str::<Vec<ChatMessage>>(&step.parts_json)
                else {
                    continue;
                };
                if foreign {
                    for message in &mut decoded {
                        message.strip_provider_data();
                    }
                }
                messages.extend(decoded);
            }
            TurnStepKind::Response => {
                let Ok(parts) = serde_json::from_str::<Vec<MessagePart>>(&step.parts_json) else {
                    continue;
                };
                let mut message = ChatMessage {
                    role: ChatRole::Assistant,
                    parts,
                };
                if foreign {
                    message.strip_provider_data();
                }
                messages.push(message);
            }
        }
    }
    drop_dangling_tool_calls(&mut messages);
    messages
}

/// Removes tool calls that never got a result, and the messages left empty by
/// it.
///
/// A round that hit the tool limit, or a turn the person stopped, may have
/// recorded a call the head never ran. Sending it back would hand the provider a
/// call with no answer, which several of them refuse outright.
fn drop_dangling_tool_calls(messages: &mut Vec<ChatMessage>) {
    let answered: BTreeSet<String> = messages
        .iter()
        .flat_map(|message| message.parts.iter())
        .filter_map(|part| match part {
            MessagePart::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    for message in &mut *messages {
        message.parts.retain(|part| match part {
            MessagePart::ToolCall { id, .. } => answered.contains(id),
            _ => true,
        });
    }
    messages.retain(|message| !message.parts.is_empty());
}

/// The tools the head keeps: the built-in search and the approved pinned ones,
/// with the plugin that owns each pinned one.
fn head_tools(inner: &Arc<KernelInner>) -> (Vec<ToolDef>, BTreeMap<String, PluginId>) {
    let mut tools = vec![session_search_tool()];
    let mut owners = BTreeMap::new();
    for (plugin_id, tool) in inner.plugins.head_pinned_tools() {
        owners.insert(tool.name.clone(), plugin_id);
        tools.push(tool);
    }
    (tools, owners)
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
        user_name: USER_NAME,
        now,
        summary: prepared.summary.as_deref(),
        timeline: &prepared.timeline,
        replay: &prepared.replay,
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
        let LanguageDelta::Text { text, .. } = delta else {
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
    let (mut request, quick_cancel) = spawn_quick_reply(inner, context, first_text.clone());
    // A call that settles on its own is never waited on: the person either heard
    // it, or the main reply starts at once instead of holding the turn for the
    // whole budget.
    let start = quick_start(&first_text, &mut request, QUICK_REPLY_TTFT_MS).await;
    let early = matches!(start, QuickStart::Settled(_)) && context.spoken().trim().is_empty();
    let outcome = match start {
        QuickStart::Settled(result) => result,
        QuickStart::Spoke => request.await,
        QuickStart::Expired => {
            // The first token came too late: the QuickReply is skipped entirely.
            quick_cancel.cancel();
            request.abort();
            if cancel.is_cancelled() {
                return Err(KernelError::timeout(
                    "the turn was stopped before the quick reply spoke",
                ));
            }
            return Ok(None);
        }
    };
    match outcome {
        Ok(Ok(_)) => {}
        // A QuickReply that failed before it spoke costs the person nothing but
        // the silence it was meant to fill, so the main reply goes ahead. After
        // it spoke, the main reply is what continues it.
        Ok(Err(error))
            if early
                || context.emitted()
                || error.reason == ene_domain::types::ErrorReason::Timeout =>
        {
            return Ok(None);
        }
        Ok(Err(error)) => return Err(error),
        Err(_) if early => return Ok(None),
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

/// Where a QuickReply got to before the main reply had to start.
enum QuickStart {
    /// Its first token reached the person.
    Spoke,
    /// The call ended by itself, before or after its first token.
    Settled(QuickSettlement),
    /// The budget ran out with nothing heard.
    Expired,
}

/// The result of a QuickReply call that ended by itself.
type QuickSettlement = Result<KernelResult<LanguageResponse>, JoinError>;

/// Waits for the first token, the call settling, or the budget, whichever comes
/// first: a call that answers with nothing must not hold the turn.
async fn quick_start(
    first_text: &Semaphore,
    request: &mut JoinHandle<KernelResult<LanguageResponse>>,
    budget_ms: u64,
) -> QuickStart {
    let budget = tokio::time::sleep(std::time::Duration::from_millis(budget_ms));
    tokio::pin!(budget);
    tokio::select! {
        permit = first_text.acquire() => match permit {
            Ok(_) => QuickStart::Spoke,
            Err(_) => QuickStart::Expired,
        },
        result = request => QuickStart::Settled(result),
        () = &mut budget => QuickStart::Expired,
    }
}

/// Starts one QuickReply call, and answers the handle and the token that stops
/// it.
fn spawn_quick_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    first_text: Arc<Semaphore>,
) -> (
    JoinHandle<KernelResult<LanguageResponse>>,
    CancellationToken,
) {
    let plan = context.plan;
    let sink = Arc::new(TurnSink {
        inner: inner.clone(),
        state: context.state.clone(),
        turn_id: context.turn_id.clone(),
        companion_id: plan.companion_id.clone(),
        phase: DeltaPhase::QuickReply,
        audio_output: context.prepared.audio_output,
        first_text: Some(first_text),
        seen_text: AtomicBool::new(false),
    });
    let now = now_iso8601();
    let messages = build_dialogue_messages(
        &dialogue_prompt(plan, context.prepared, &now),
        &prompt_context(context.prepared, None),
        &plan.text,
    );
    let quick_cancel = context.cancel.child_token();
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
                    tool_choice: ToolChoice::None,
                    reasoning: ReasoningDepth::Minimal,
                    max_tokens: Some(QUICK_REPLY_TOKENS),
                    priority: ModelPriority::Interactive,
                    local_only,
                    sink: Some(sink),
                },
                &task_cancel,
            )
            .await
    });
    (request, quick_cancel)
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
    if let Some(latest) = messages.last_mut() {
        latest
            .parts
            .extend(plan.images.iter().map(|image| MessagePart::Image {
                media_type: image.media_type.clone(),
                data: image.data.clone(),
                provider_data: None,
            }));
    }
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
    let mut position = 0;
    record_step(
        inner,
        context.turn_id,
        position,
        TurnStepKind::Input,
        step_json(&messages),
        Some(&prepared.model),
    )
    .await;
    let mut runs = Vec::new();
    for round in 0..=MAX_TOOL_ROUNDS {
        // The tool list stays in place and only the choice changes, so the
        // prefix cache survives the last round.
        let final_round = round == MAX_TOOL_ROUNDS;
        position += 1;
        let (model, response) = inner
            .router
            .language_with(
                LanguageCall {
                    slot: SLOT_LANGUAGE,
                    companion_id: Some(&plan.companion_id),
                    messages: messages.clone(),
                    tools: prepared.tools.clone(),
                    tool_choice: if final_round {
                        ToolChoice::None
                    } else {
                        ToolChoice::Auto
                    },
                    reasoning: ReasoningDepth::Default,
                    max_tokens: Some(MAX_TOKENS),
                    priority: ModelPriority::Interactive,
                    local_only: plan.local_only,
                    sink: Some(sink.clone()),
                },
                cancel,
            )
            .await?;
        if !sink.take_streamed() && !response.text().is_empty() {
            sink.on_delta(LanguageDelta::Text {
                text: response.text(),
                provider_data: None,
            });
        }
        record_step(
            inner,
            context.turn_id,
            position,
            TurnStepKind::Response,
            step_json(&response.parts),
            Some(&model),
        )
        .await;
        let calls = response.tool_calls();
        if calls.is_empty() {
            break;
        }
        if final_round {
            // The tools are already forbidden, so a call now is the model
            // choosing silence: answering nothing would look like a reply.
            if !context.emitted() {
                return Err(KernelError::unavailable(
                    "the model kept calling tools instead of answering",
                ));
            }
            break;
        }
        messages.push(ChatMessage {
            role: ChatRole::Assistant,
            parts: response.parts.clone(),
        });
        for call in &calls {
            position += 1;
            let output = run_tool(inner, context, call, cancel).await;
            runs.push(ToolRun {
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                output: output.text.clone(),
            });
            let tool_message =
                ChatMessage::tool_result(call.id.clone(), output.text, output.is_error);
            record_step(
                inner,
                context.turn_id,
                position,
                TurnStepKind::ToolResult,
                step_json(std::slice::from_ref(&tool_message)),
                Some(&model),
            )
            .await;
            messages.push(tool_message);
        }
    }
    sink.flush();
    Ok(runs)
}

/// Runs one internal tool call, screened by the safety pipeline, and audits it.
///
/// The call is frozen before anything runs, so the tool, arguments, scope and
/// receiver the hooks approve are exactly what executes. A `head_pinned` tool
/// never runs on its own: a `Deny` is final, and a `Suspend` cannot park the
/// head, which keeps the dialogue unblocked.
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
    let owner = context.prepared.pinned_owners.get(&call.name).cloned();
    let target = match &owner {
        Some(plugin_id) => CallTarget::Plugin {
            plugin_id: plugin_id.clone(),
        },
        None => CallTarget::Core,
    };
    let frozen = FrozenCall::new(target, call.name.clone(), call.arguments.clone(), scope);
    let outcome = match &owner {
        Some(_) => {
            let approval = dialogue_approval(context.plan);
            pinned_call(inner, call, &frozen, &approval, cancel).await
        }
        None if call.name == SESSION_SEARCH => core_call(inner, context, call).await,
        None => failed(&KernelError::not_found(format!(
            "`{}` is not a tool the head may call",
            call.name
        ))),
    };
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

/// The read-only context a `head_pinned` tool's hooks are shown. The head runs no
/// work session, so the goal is what the person just asked for.
fn dialogue_approval(plan: &TurnPlan) -> ToolApprovalContext {
    ToolApprovalContext {
        work_session_id: WorkSessionId::new_uuid(),
        goal: plan.text.clone(),
        origin: WorkOrigin::User,
        recent_observation_text: None,
        recent_blob_ids: Vec::new(),
    }
}

/// Runs one `head_pinned` plugin tool only after the `before_tool` chain let it
/// through, so the veto and fail-closed invariants also hold for the head.
async fn pinned_call(
    inner: &Arc<KernelInner>,
    call: &ModelToolCall,
    frozen: &FrozenCall,
    approval: &ToolApprovalContext,
    cancel: &CancellationToken,
) -> ToolCallOutput {
    match inner
        .plugins
        .run_before_tool(frozen, approval, cancel)
        .await
    {
        BeforeToolDecision::Allow => {
            match inner
                .plugins
                .call_tool(
                    &call.name,
                    call.arguments.clone(),
                    Some(frozen.scope().clone()),
                    cancel,
                )
                .await
            {
                Ok((_, output)) => output,
                Err(error) => failed(&error),
            }
        }
        BeforeToolDecision::Deny(reason) => ToolCallOutput {
            text: reason,
            is_error: true,
            blob_ids: Vec::new(),
        },
        BeforeToolDecision::Suspend { .. } => ToolCallOutput {
            text: format!(
                "`{}` は人の確認が要るため、ここでは実行していません。確認は作業セッションで行ってください。",
                frozen.tool_name()
            ),
            is_error: true,
            blob_ids: Vec::new(),
        },
    }
}

/// Runs one of the kernel's own tools.
async fn core_call(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ModelToolCall,
) -> ToolCallOutput {
    let output = session_search(inner, context.plan, &call.arguments).await;
    match output {
        Ok(text) => ToolCallOutput {
            text,
            is_error: false,
            blob_ids: Vec::new(),
        },
        Err(error) => failed(&error),
    }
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

/// Saves the reply and lets compaction run behind it.
///
/// A turn the person stopped while it was completing is closed as stopped
/// without saving: the reply was never theirs to keep.
async fn complete(
    inner: Arc<KernelInner>,
    context: &TurnContext<'_>,
    runs: Vec<ToolRun>,
) -> TurnEnd {
    if context.stopped() {
        tracing::info!(
            companion = %context.plan.companion_id,
            "the reply was dropped because the turn was stopped while it was written"
        );
        return end_unsaved(&inner, context.turn_id, context.emitted()).await;
    }
    keep_reply(&inner, context, runs).await;
    crate::compact::spawn_if_needed(inner.clone(), context.plan.companion_id.clone());
    close_record(&inner, context.turn_id, TurnPhase::Completed, None).await;
    TurnEnd {
        phase: TurnPhase::Completed,
        failure: None,
        spoke: context.emitted(),
    }
}

/// Stores what the turn said, and tells the clients, when there was anything.
async fn keep_reply(inner: &Arc<KernelInner>, context: &TurnContext<'_>, runs: Vec<ToolRun>) {
    let (text, silent) = {
        let state = context.state.lock();
        (state.display.clone(), state.parser.is_silent())
    };
    if !silent && !text.trim().is_empty() {
        match save_reply(inner, context, &text, &runs).await {
            Ok(message) => inner.emit(KernelEvent::ChatMessage { message }),
            Err(error) => tracing::warn!(%error, "the reply was not saved"),
        }
    }
}

/// Ends a turn without saving anything, and closes its record as stopped.
async fn end_unsaved(inner: &Arc<KernelInner>, turn_id: &TurnId, spoke: bool) -> TurnEnd {
    close_record(inner, turn_id, TurnPhase::Stopped, None).await;
    TurnEnd::stopped(spoke)
}

async fn save_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    text: &str,
    runs: &[ToolRun],
) -> KernelResult<StoredMessage> {
    let plan = context.plan;
    // Everyone on the presence the companion is on now hears it, and so does
    // the companion itself, even when it answers a device it is not shown on.
    let witnesses = inner.with_state(|state| {
        let mut witnesses = state
            .presence_of(&plan.companion_id)
            .map_or_else(Vec::new, |presence| {
                state.companions_on(&presence.client_id)
            });
        if !witnesses.contains(&plan.companion_id) {
            witnesses.push(plan.companion_id.clone());
        }
        witnesses
    });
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
        speaker_kind: SpeakerKind::Companion,
        companion_id: Some(plan.companion_id.clone()),
        speaker_name: context.prepared.companion.profile.name.clone(),
        turn_id: Some(context.turn_id.clone()),
        origin_utterance_id: Some(plan.utterance_id.clone()),
        origin_client_id: Some(plan.client_id.clone()),
        input: None,
        text: text.to_owned(),
        attachments_json: "[]".to_owned(),
        interrupted: false,
        client_message_id: None,
        internal_tool_json,
        created_at: now_iso8601(),
    };
    Ok(inner.store.append_message(&message, &witnesses).await?)
}

/// Ends a turn that could not answer: stopped when it was cancelled, failed
/// otherwise.
async fn ended(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    said: Option<Arc<StoredMessage>>,
    error: KernelError,
) -> TurnEnd {
    let spoke = context.emitted();
    if context.stopped() {
        return end_unsaved(inner, context.turn_id, spoke).await;
    }
    fail(inner, context.plan, context.turn_id, said, error, spoke).await
}

/// Ends a turn that could not answer, retracting what nobody answered.
async fn fail(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    said: Option<Arc<StoredMessage>>,
    error: KernelError,
    spoke: bool,
) -> TurnEnd {
    if plan.redelivery {
        // The person already saw this news fail once.
        return end_unsaved(inner, turn_id, spoke).await;
    }
    let retracted_text = match said.filter(|_| !spoke).and_then(Arc::into_inner) {
        // This was the last turn that could answer it, so the message is taken
        // back and the client puts the text back in the input box. While
        // another companion in the room may still answer, it stays: sending it
        // again would say it twice.
        Some(said) => retract(inner, &said).await,
        None => None,
    };
    tracing::warn!(reason = %error, companion = %plan.companion_id, "the turn failed");
    close_record(inner, turn_id, TurnPhase::Failed, Some(&error.message)).await;
    TurnEnd {
        phase: TurnPhase::Failed,
        failure: Some(TurnFailure {
            kind: error.reason,
            reason: error.message,
            retracted_text,
        }),
        spoke,
    }
}

/// Takes an unanswered message back out of the timeline of everyone who
/// witnessed it, and answers the text the person may resend.
///
/// Only a trailing message is retracted: a message another turn already
/// answered is behind this one, so history is left alone rather than rewritten.
async fn retract(inner: &Arc<KernelInner>, said: &StoredMessage) -> Option<String> {
    let mut retracted = false;
    for companion_id in &said.witness_companion_ids {
        match inner
            .store
            .delete_message_if_trailing(companion_id, &said.id)
            .await
        {
            Ok(true) => retracted = true,
            Ok(false) => tracing::info!(
                companion = %companion_id,
                "the unanswered message was not the trailing one, so it stays"
            ),
            Err(failure) => {
                tracing::warn!(%failure, "the unanswered message was not retracted");
            }
        }
    }
    retracted.then(|| said.text.clone())
}
