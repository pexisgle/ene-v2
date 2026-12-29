//! The `cascade` text dialogue: one companion answering one utterance.
//!
//! A turn is a plan fixed before any IO, a prompt assembled from the four
//! layers, a streamed reply split by [`ExpressionParser`], a bounded internal
//! tool loop, and one stored message.
//!
//! `turn_steps` keeps only the stable part of a turn: the person's own input
//! message, the model's `AssistantMessage` exactly as the provider produced it
//! (reasoning, signatures, `native` items and `origin` included), and the tool
//! results. This turn's `dynamic_tail` is never written back, so a past turn
//! replays unchanged and a corrected old memory cannot linger inside it
//! ([models](docs/design/models.md) 7-2). A failure before anything was heard
//! retracts the person's trailing message so they can try again.

use crate::{
    KernelInner,
    clock::{now_in_timezone, now_iso8601},
    error::{KernelError, KernelResult},
    models::{LanguageCall, ResolvedModel, SLOT_LANGUAGE},
    prompt::{DialoguePrompt, PresenceView, PromptContext, USER_NAME, build_dialogue_messages},
    settings,
};
use ene_domain::{
    expression::{ExpressionParser, ParsedChunk},
    id::{ClientId, CompanionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{CallScope, CallTarget, FrozenCall},
    speech::SpeechGuide,
    types::{
        BodyCatalog, ErrorReason, LocalizedText, Modality, ModelPriority, Risk, SpeakerKind,
        ToolDef, ToolExposure,
    },
};
use ene_plugin_abi::{
    hooks::{AfterToolInput, ToolCallOutput, ToolOutcome},
    host::LanguageDeltaSink,
    model::{
        AssistantContent, AssistantMessage, CallId, ChatImage, LanguageDelta, Message, ToolCall,
        ToolChoice, ToolResult, ToolResultContent, UserContent,
    },
};
use ene_protocol::control::{TurnFailure, TurnPhase};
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
use tokio_util::sync::CancellationToken;

/// How much raw history one turn is shown when no turn was recorded yet.
const HISTORY_MESSAGES: u32 = 40;
/// How many tool round trips a turn may take before it must answer.
const MAX_TOOL_ROUNDS: u32 = 8;
/// The output ceiling of one reply.
const MAX_TOKENS: u32 = 1024;
/// The built-in past-conversation search the head always keeps.
const SESSION_SEARCH: &str = "session_search";
/// The plugin id the loop's own notes are labelled with.
const KERNEL_NOTES: &str = "ene.kernel";

/// One turn, fixed before any IO starts.
#[derive(Clone, Debug)]
pub(crate) struct TurnPlan {
    pub companion_id: CompanionId,
    pub client_id: ClientId,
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
    /// The recorded turns since the last compaction, replayed as they were
    /// sent: their input, the model's own answers and the tool results.
    replay: Vec<Message>,
    /// The model this turn will speak with, so a recorded reply from another
    /// one is replayed without its foreign provider items.
    model: ResolvedModel,
    /// The IANA timezone the prompt shows "now" in.
    timezone: String,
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
    inner.with_state(|state| state.set_turn_phase(&turn_id, TurnPhase::Speaking));

    match stream_reply(&inner, &context, &cancel).await {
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

/// The word the store keeps for one phase.
fn phase_word(phase: TurnPhase) -> &'static str {
    match phase {
        TurnPhase::Thinking | TurnPhase::Speaking => "thinking",
        TurnPhase::Completed => "completed",
        TurnPhase::Stopped => "stopped",
        TurnPhase::Failed => "failed",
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
    let timezone = settings::load(&inner.store).await?.timezone;
    Ok(Some(PreparedTurn {
        companion,
        summary,
        timeline,
        replay,
        model,
        timezone,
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

/// The stable history of every turn since the last compaction, in the order it
/// was sent: the person's input, the model's own answer, the tool results it
/// asked for, and so on.
///
/// A failed turn is skipped: the message it was answering may have been taken
/// back out of the timeline, so replaying its input would bring it back. Steps
/// written by another connection or model keep their readable text but lose
/// their `native` items, which only the provider that produced them may read.
fn replay_messages(
    turns: &[(TurnRecord, Vec<TurnStepRecord>)],
    current: &ResolvedModel,
) -> Vec<Message> {
    let mut messages = Vec::new();
    for (_, steps) in turns.iter().filter(|(turn, _)| turn.state != "failed") {
        for step in steps {
            let foreign = step.connection_id.as_ref() != Some(&current.connection.id)
                || step.model.as_deref() != Some(current.model_id.as_str());
            match step.kind {
                TurnStepKind::Input | TurnStepKind::ToolResult => {
                    let Ok(message) = serde_json::from_str::<Message>(&step.parts_json) else {
                        continue;
                    };
                    messages.push(message);
                }
                TurnStepKind::Response => {
                    let Ok(assistant) = serde_json::from_str::<AssistantMessage>(&step.parts_json)
                    else {
                        continue;
                    };
                    let assistant = if foreign {
                        without_native(assistant)
                    } else {
                        assistant
                    };
                    if assistant.content.is_empty() {
                        continue;
                    }
                    messages.push(Message::Assistant(assistant));
                }
            }
        }
    }
    drop_dangling_tool_calls(&mut messages);
    messages
}

/// The same answer without the provider items it was decoded from: what a
/// different wire, provider or model may still read.
fn without_native(assistant: AssistantMessage) -> AssistantMessage {
    AssistantMessage::new(
        assistant
            .content
            .into_iter()
            .map(AssistantContent::into_canonical)
            .collect(),
    )
    .with_origin(assistant.origin)
    .with_stop(assistant.stop)
}

/// Removes tool calls that never got a result, and the messages left empty by
/// it.
///
/// A round that hit the tool limit, or a turn the person stopped, may have
/// recorded a call the head never ran. Sending it back would hand the provider a
/// call with no answer, which several of them refuse outright.
fn drop_dangling_tool_calls(messages: &mut Vec<Message>) {
    let answered: BTreeSet<CallId> = messages
        .iter()
        .filter_map(tool_results)
        .flatten()
        .filter_map(UserContent::as_tool_result)
        .map(|result| result.call.clone())
        .collect();
    for message in messages.iter_mut() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        let kept: Vec<AssistantContent> = assistant
            .content
            .iter()
            .filter(|content| match content {
                AssistantContent::ToolCall(call) => answered.contains(&call.id),
                _ => true,
            })
            .cloned()
            .collect();
        *assistant = AssistantMessage::new(kept)
            .with_origin(assistant.origin.clone())
            .with_stop(assistant.stop.clone());
    }
    let asked: BTreeSet<CallId> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .flat_map(AssistantMessage::tool_calls)
        .map(|call| call.id.clone())
        .collect();
    for message in messages.iter_mut() {
        if let Message::User { content } = message {
            content.retain(|part| match part {
                UserContent::ToolResult(result) => asked.contains(&result.call),
                _ => true,
            });
        }
    }
    messages.retain(|message| match message {
        Message::System { .. } => true,
        Message::User { content } => !content.is_empty(),
        Message::Assistant(assistant) => !assistant.content.is_empty(),
    });
}

/// Every tool result one message hands back, if it hands back any.
fn tool_results(message: &Message) -> Option<&[UserContent]> {
    match message {
        Message::User { content } => Some(content),
        _ => None,
    }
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
        annotations: Some(Risk::ReadOnly.default_annotations()),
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

fn prompt_context(prepared: &PreparedTurn) -> PromptContext<'_> {
    PromptContext {
        static_prefixes: &prepared.static_prefixes,
        dynamic_tails: &prepared.dynamic_tails,
    }
}

/// One reply's stream, split as it arrives and passed on as it is heard.
struct TurnSink {
    inner: Arc<KernelInner>,
    state: Arc<Mutex<StreamState>>,
    turn_id: TurnId,
    audio_output: bool,
    seen_text: AtomicBool,
}

impl LanguageDeltaSink for TurnSink {
    fn on_delta(&self, delta: LanguageDelta) {
        let LanguageDelta::Text { text } = delta else {
            return;
        };
        if !text.is_empty() {
            self.seen_text.store(true, Ordering::SeqCst);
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
                .with_state(|state| state.turn_text(&turn_id, &text));
        }
        if !chunk.expressions.is_empty() && !self.audio_output {
            let turn_id = self.turn_id.clone();
            let expressions = chunk.expressions;
            self.inner
                .with_state(|state| state.turn_expressions(&turn_id, expressions));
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

/// Builds this turn's prompt, records the person's own message as the turn's
/// input, and opens the sink its answer is streamed into.
///
/// Only the input message is recorded: this turn's `dynamic_tail` is for this
/// turn alone and is never written back, so the past stays replayable
/// unchanged ([models](docs/design/models.md) 7-2).
async fn open_stream(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
) -> (Vec<Message>, Arc<TurnSink>) {
    let plan = context.plan;
    let prepared = context.prepared;
    let now = now_in_timezone(&prepared.timezone);
    let mut messages = build_dialogue_messages(
        &dialogue_prompt(plan, prepared, &now),
        &prompt_context(prepared),
        &plan.text,
    );
    append_images(&mut messages, &plan.images);
    if let Some(latest) = messages.last() {
        record_step(
            inner,
            context.turn_id,
            0,
            TurnStepKind::Input,
            step_json(latest),
            Some(&prepared.model),
        )
        .await;
    }
    let sink = Arc::new(TurnSink {
        inner: inner.clone(),
        state: context.state.clone(),
        turn_id: context.turn_id.clone(),
        audio_output: prepared.audio_output,
        seen_text: AtomicBool::new(false),
    });
    (messages, sink)
}

/// Streams the reply, running internal tools until the model answers in words.
async fn stream_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    cancel: &CancellationToken,
) -> KernelResult<Vec<ToolRun>> {
    let plan = context.plan;
    let prepared = context.prepared;
    let (mut messages, sink) = open_stream(inner, context).await;
    let mut runs = Vec::new();
    let mut retried = false;
    let mut position = 0;
    for round in 0..=MAX_TOOL_ROUNDS {
        // The tool list stays in place and only the choice changes, so the
        // prefix cache survives the last round.
        let final_round = round == MAX_TOOL_ROUNDS;
        position += 1;
        let recalled = inner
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
                    reasoning: None,
                    max_tokens: Some(MAX_TOKENS),
                    priority: ModelPriority::Interactive,
                    local_only: plan.local_only,
                    sink: Some(sink.clone()),
                },
                cancel,
            )
            .await;
        let (model, response) = match recalled {
            Ok(answer) => answer,
            // A provider refused the history it was handed, which is what an
            // expired reasoning signature looks like: the signatures go, and
            // the same call is sent once more ([models](docs/design/models.md)
            // 7-2).
            Err(error) if !retried && error.reason == ErrorReason::UnsupportedInput => {
                if !strip_native_history(&mut messages) {
                    return Err(error);
                }
                retried = true;
                tracing::info!(
                    companion = %plan.companion_id,
                    "the provider refused a replayed signature, so the history is sent without one"
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        if !sink.take_streamed() && !response.text().is_empty() {
            sink.on_delta(LanguageDelta::Text {
                text: response.text(),
            });
        }
        record_step(
            inner,
            context.turn_id,
            position,
            TurnStepKind::Response,
            step_json(&response.message),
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
        messages.push(Message::Assistant(response.message.clone()));
        for call in &calls {
            position += 1;
            let output = run_tool(inner, context, call, cancel).await;
            runs.push(ToolRun {
                name: call.function.name.as_str().to_owned(),
                arguments: call.function.arguments_value(),
                output: output.text.clone(),
            });
            let tool_message = tool_result_message(call, output);
            record_step(
                inner,
                context.turn_id,
                position,
                TurnStepKind::ToolResult,
                step_json(&tool_message),
                Some(&model),
            )
            .await;
            messages.push(tool_message);
        }
    }
    sink.flush();
    Ok(runs)
}

/// Attaches the images of this stimulus to the latest input, which is the one
/// message they belong to.
fn append_images(messages: &mut [Message], images: &[ChatImage]) {
    if images.is_empty() {
        return;
    }
    let Some(Message::User { content }) = messages.last_mut() else {
        return;
    };
    content.extend(images.iter().map(image_block));
}

/// One image as the model reads it.
///
/// `ene-plugin-abi` re-exports `rig-core`'s message types but not its media
/// type vocabulary, so the declared type travels through the block's own JSON
/// shape; a type this build cannot name leaves the bytes for the provider to
/// sniff.
fn image_block(image: &ChatImage) -> UserContent {
    let media_type = match image.media_type.as_str() {
        "image/jpeg" => Some("jpeg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        "image/svg+xml" => Some("svg"),
        _ => None,
    };
    let block = json!({
        "type": "image",
        "data": { "type": "raw", "value": image.data },
        "media_type": media_type,
    });
    serde_json::from_value(block)
        .unwrap_or_else(|_| UserContent::image_raw(image.data.clone(), None, None))
}

/// Removes the provider items from every replayed answer, and answers whether
/// there was any to remove.
fn strip_native_history(messages: &mut [Message]) -> bool {
    let mut stripped = false;
    for message in messages.iter_mut() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        if assistant
            .content
            .iter()
            .any(|content| content.native_item().is_some())
        {
            stripped = true;
        }
        let content = assistant
            .content
            .drain(..)
            .map(AssistantContent::into_canonical)
            .collect();
        *assistant = AssistantMessage::new(content)
            .with_origin(assistant.origin.clone())
            .with_stop(assistant.stop.clone());
    }
    stripped
}

/// The user message that hands one tool result back to the model.
fn tool_result_message(call: &ToolCall, output: ToolCallOutput) -> Message {
    Message::User {
        content: vec![UserContent::ToolResult(ToolResult {
            call: call.id.clone(),
            name: call.function.name.clone(),
            content: vec![ToolResultContent::text(output.text)],
            is_error: output.is_error,
        })],
    }
}

/// Runs one internal tool call and audits it.
///
/// The call is frozen before anything runs, so what the audit records is the
/// call that ran. A `head_pinned` tool runs straight away: it never leaves the
/// machine, has no command and the person approved it by name, which is what
/// keeps the dialogue unblocked and means no `before_tool` hook is asked. It is
/// still audited by `after_tool`. Any other name is refused here.
async fn run_tool(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> ToolCallOutput {
    let started = std::time::Instant::now();
    let name = call.function.name.as_str();
    let scope = CallScope::DialogueTurn {
        turn_id: context.turn_id.clone(),
    };
    let owner = context.prepared.pinned_owners.get(name).cloned();
    let target = match &owner {
        Some(plugin_id) => CallTarget::Plugin {
            plugin_id: plugin_id.clone(),
        },
        None => CallTarget::Core,
    };
    let frozen = FrozenCall::new(
        target,
        name.to_owned(),
        call.function.arguments_value(),
        scope,
    );
    let refused = owner.is_none() && name != SESSION_SEARCH;
    let outcome = match &owner {
        Some(_) => match inner
            .plugins
            .call_tool(
                name,
                call.function.arguments_value(),
                Some(frozen.scope().clone()),
                cancel,
            )
            .await
        {
            Ok((_, output)) => output,
            Err(error) => failed(&error),
        },
        None if name == SESSION_SEARCH => core_call(inner, context, call).await,
        None => failed(&KernelError::not_found(format!(
            "`{name}` is not a tool the head may call"
        ))),
    };
    inner
        .plugins
        .run_after_tool(
            &AfterToolInput {
                call: frozen,
                outcome: if refused {
                    ToolOutcome::Denied
                } else if outcome.is_error {
                    ToolOutcome::Failed
                } else {
                    ToolOutcome::Succeeded
                },
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                summary: Some(outcome.text.chars().take(200).collect()),
            },
            cancel,
        )
        .await;
    outcome
}

/// Runs one of the kernel's own tools.
async fn core_call(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ToolCall,
) -> ToolCallOutput {
    let output = session_search(inner, context.plan, &call.function.arguments_value()).await;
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
            Ok(message) => inner.with_state(|state| state.message_saved(&message)),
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
    if retracted_text.is_some() {
        // A message that was on the timeline is gone, so the epoch moved on.
        inner.with_state(super::state::CoreState::message_retracted);
    }
    tracing::warn!(reason = %error, companion = %plan.companion_id, "the turn failed");
    if error.reason == ErrorReason::ContextOverflow {
        // The answer did not fit the model, so the older history is folded
        // now rather than waiting for the soft thresholds.
        crate::compact::spawn_forced(inner.clone(), plan.companion_id.clone());
    }
    close_record(inner, turn_id, TurnPhase::Failed, Some(&error.message)).await;
    TurnEnd {
        phase: TurnPhase::Failed,
        failure: Some(TurnFailure {
            reason: error.reason,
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
