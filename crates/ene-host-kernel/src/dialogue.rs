//! The `cascade` text dialogue: one companion answering one utterance.
//!
//! A turn is a plan fixed before any IO, a prompt from the four layers, a
//! streamed reply split by `ExpressionParser`, a bounded internal tool loop and
//! one stored message. The record is written before the prompt is built, so a
//! restart can tell what was in flight.
//!
//! `turn_steps` keeps only the stable part of a turn, so this turn's
//! `dynamic_tail` is never written back and the past replays unchanged
//! ([models](docs/design/models.md) 7-2).
//!
//! Whatever the person was already shown is kept, and only a turn that showed
//! nothing takes their words back so they can say them again.

use crate::{
    KernelInner,
    clock::{now_in_timezone, now_iso8601},
    error::{KernelError, KernelResult},
    gesture_only,
    history::{self, ProjectedHistory},
    models::{LanguageCall, ResolvedModel, SLOT_LANGUAGE},
    prompt::{DialoguePrompt, build_dialogue_messages},
    settings, stimulus_kind_name, stimulus_text, word,
};
use ene_domain::{
    expression::{ExpressionParser, ParsedChunk},
    id::{BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{CallScope, CallTarget, FrozenCall, Stimulus, StimulusKind},
    types::{
        BodyCatalog, ErrorReason, LocalizedText, Modality, ModelPriority, Risk, SpeakerKind,
        ToolDef, ToolExposure,
    },
};
use ene_plugin_abi::{
    hooks::{AfterToolInput, ToolCallOutput, ToolOutcome},
    host::{LanguageDeltaSink, PluginToolCall},
    model::{
        AssistantContent, AssistantMessage, FinishReason, Message, ToolCall, ToolChoice,
        ToolResult, ToolResultContent, UserContent, blob_reference,
    },
};
use ene_protocol::control::{TurnFailure, TurnPhase};
use ene_store::{
    timeline::{NewMessage, StoredMessage},
    turns::{NewTurn, TurnEnding, TurnMessage, TurnRecord, TurnStepKind, TurnStepRecord},
};
use jiff::Timestamp;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio_util::sync::CancellationToken;
/// How many messages of the timeline one turn is shown at most.
const HISTORY_MESSAGES: u32 = 200;
/// How many tool round trips a turn may take before it must answer.
const MAX_TOOL_ROUNDS: u32 = 8;
/// The built-in past-conversation search the head always keeps.
const SESSION_SEARCH: &str = "session_search";
/// The built-in quiet deadline the head always keeps.
const QUIET: &str = "quiet";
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
    /// The images of the stimulus, named by the blobs the model router reads
    /// right before the call: the bytes are never recorded.
    pub blob_ids: Vec<BlobId>,
    /// The stimulus kind that caused the turn, written as its own word only
    /// where the turn record is.
    pub cause_kind: StimulusKind,
    /// The heading the answer is shown under, when the cause has one.
    pub cause_label: Option<String>,
    /// This turn shows a gesture and no words, as a stimulus a hook marked
    /// `gesture_only` asks for.
    pub gesture_only: bool,
    /// What the loop kept for this turn, added as one more `dynamic_tail`.
    pub notes: Vec<String>,
    /// This turn retries news the person already saw fail.
    pub redelivery: bool,
}

impl TurnPlan {
    /// The plan one stimulus makes, answering the utterance it is given.
    pub(crate) fn from_stimulus(
        companion_id: CompanionId,
        client_id: ClientId,
        utterance_id: UtteranceId,
        stimulus: &Stimulus,
    ) -> Self {
        Self {
            companion_id,
            client_id,
            utterance_id,
            said: None,
            text: stimulus_text(stimulus, None),
            blob_ids: stimulus.blob_ids.clone(),
            local_only: stimulus.local_only,
            gesture_only: gesture_only(stimulus),
            cause_kind: stimulus.kind,
            cause_label: word(stimulus, "label"),
            notes: Vec::new(),
            redelivery: false,
        }
    }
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

/// How a turn ended, before its record says so.
enum Cut {
    /// It answered in full, with the internal tools it ran.
    Complete(Vec<ToolRun>),
    /// The person stopped it, or something else cut it off.
    Stopped,
    /// It could not answer.
    Failed(KernelError),
}

impl Cut {
    fn completed(&self) -> bool {
        matches!(self, Self::Complete(_))
    }
}

/// What the prompt, the parser and the tools are built from.
struct PreparedTurn {
    companion: ene_store::companions::StoredCompanion,
    summary: Option<String>,
    /// The timeline with the recorded turns replayed in place.
    history: ProjectedHistory,
    /// The IANA timezone the prompt shows "now" in.
    timezone: String,
    body: BodyCatalog,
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
    /// Whether the person has been shown anything yet, so the phase is told
    /// once and before the frame that shows it.
    speaking: bool,
    /// The provider streamed text in the round that just ended.
    seen_text: bool,
    /// How much of `display` the recorded model rounds already hold, so a reply
    /// cut off inside a round adds only what it showed after the last one.
    recorded: usize,
    /// The last step position written; step 0 is the input, written with the
    /// turn itself.
    position: i64,
    /// The connection and model of the last round answered, which the record of
    /// a cut-off reply names.
    round_model: Option<(ConnectionId, String)>,
}

impl StreamState {
    fn new(parser: ExpressionParser) -> Self {
        Self {
            parser,
            display: String::new(),
            speaking: false,
            seen_text: false,
            recorded: 0,
            position: 0,
            round_model: None,
        }
    }

    /// Whether anything was shown: the display is what was.
    fn emitted(&self) -> bool {
        !self.display.is_empty()
    }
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
    sink: &'a Arc<TurnSink>,
    turn_id: &'a TurnId,
    /// Whether this turn answers the person's own words. It is read before the
    /// turn takes those words, which is why it travels on its own.
    answering: bool,
    /// The token that stops this turn.
    cancel: &'a CancellationToken,
}

impl TurnContext<'_> {
    fn emitted(&self) -> bool {
        self.sink.state.lock().emitted()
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
    // Whether the person is the one being answered, read before their words
    // leave the plan: a tool that acts for them must know.
    let answering = said.is_some();
    let input = input_message(&plan.text, &plan.blob_ids);
    // A turn that could not be recorded has no place in the history, so it
    // fails like any other error instead of going on unrecorded.
    if let Err(error) = open_record(&inner, &plan, &turn_id, said.as_deref(), &input).await {
        return finish(inner, &plan, &turn_id, said, None, Cut::Failed(error)).await;
    }
    // The turn names its images now, and a long reply must not outlive them.
    crate::refresh_blobs(&inner, &plan.companion_id).await;

    let prepared = match prepare(&inner, &plan, &turn_id, said.as_deref(), &cancel).await {
        Ok(Some(prepared)) => prepared,
        // The person's words were erased while this turn waited for them.
        Ok(None) => return finish(inner, &plan, &turn_id, said, None, Cut::Stopped).await,
        Err(error) => {
            let cut = if cancel.is_cancelled() {
                Cut::Stopped
            } else {
                Cut::Failed(error)
            };
            return finish(inner, &plan, &turn_id, said, None, cut).await;
        }
    };
    let sink = Arc::new(TurnSink {
        inner: inner.clone(),
        state: Mutex::new(StreamState::new(parser_for(&prepared))),
        turn_id: turn_id.clone(),
        gesture_only: plan.gesture_only,
    });
    let context = TurnContext {
        plan: &plan,
        prepared: &prepared,
        sink: &sink,
        turn_id: &turn_id,
        answering,
        cancel: &cancel,
    };
    let mut messages = open_prompt(&context);
    let cut = match stream_reply(&inner, &context, &mut messages).await {
        // A stop that lands while the reply is being finished still settles it
        // as a stop, with what it showed.
        Ok(runs) if !cancel.is_cancelled() => Cut::Complete(runs),
        Ok(_) => Cut::Stopped,
        Err(_) if cancel.is_cancelled() => Cut::Stopped,
        Err(error) => Cut::Failed(error),
    };
    finish(inner, &plan, &turn_id, said, Some((&prepared, &sink)), cut).await
}

/// Writes the turn's own row, with the input it was handed, before anything
/// else: a restart can tell what was in flight, and the history knows where the
/// turn belongs.
async fn open_record(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    said: Option<&StoredMessage>,
    input: &Message,
) -> KernelResult<()> {
    let turn = NewTurn {
        id: turn_id.clone(),
        companion_id: plan.companion_id.clone(),
        cause_kind: stimulus_kind_name(plan.cause_kind),
        cause_label: plan.cause_label.clone(),
        cause_text: Some(plan.text.clone()).filter(|text| !text.trim().is_empty()),
        utterance_id: Some(plan.utterance_id.clone()),
        client_id: Some(plan.client_id.clone()),
        message: said.map(|said| TurnMessage {
            id: said.id.clone(),
            seq: said.seq,
        }),
        local_only: plan.local_only,
        input_json: step_json(input),
        state: phase_word(TurnPhase::Thinking).to_owned(),
        started_at: now_iso8601(),
    };
    inner.store.create_turn(&turn).await?;
    Ok(())
}

/// Closes the turn's row with what it became, for a turn whose job never got to
/// end it.
pub(crate) async fn close_record(
    inner: &Arc<KernelInner>,
    turn_id: &TurnId,
    phase: TurnPhase,
    reason: Option<&str>,
) {
    let ending = TurnEnding {
        turn_id: turn_id.clone(),
        state: phase_word(phase).to_owned(),
        failure_reason: reason.map(str::to_owned),
        ended_at: now_iso8601(),
        step: None,
        reply: None,
    };
    if let Err(error) = inner.store.end_turn(&ending).await {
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
    sink: &TurnSink,
    turn_id: &TurnId,
    kind: TurnStepKind,
    parts_json: String,
    model: Option<&ResolvedModel>,
) {
    let position = {
        let mut state = sink.state.lock();
        state.position += 1;
        state.position
    };
    let step = TurnStepRecord {
        turn_id: turn_id.clone(),
        position,
        kind,
        parts_json,
        connection_id: model.map(|resolved| resolved.connection.id.clone()),
        model: model.map(|resolved| resolved.model_id.clone()),
    };
    if let Err(error) = inner.store.append_turn_step(&step).await {
        tracing::warn!(%error, "a turn step was not recorded");
        return;
    }
    if kind == TurnStepKind::Response {
        let mut state = sink.state.lock();
        state.recorded = state.display.len();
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
    turn_id: &TurnId,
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
    let body = inner.with_state(|state| {
        state
            .presence_of(&plan.companion_id)
            .map_or_else(BodyCatalog::default, |presence| presence.body.clone())
    });
    let shared_presence = inner.with_state(|state| state.companions_on(&plan.client_id).len() > 1);
    let summary_record = inner.store.get_summary(&plan.companion_id).await?;
    let summary = summary_record
        .as_ref()
        .map(|record| record.summary_text.clone());
    let covered = summary_record
        .as_ref()
        .map(|record| record.up_to_message_seq);
    let page = inner
        .store
        .list_history(
            Some(&plan.companion_id),
            said.map(|said| said.seq),
            None,
            HISTORY_MESSAGES,
        )
        .await?;
    let older_messages_missing = page.has_more
        && page
            .messages
            .first()
            .is_some_and(|first| covered.is_none_or(|up_to| first.seq > up_to));
    // What the summary covers is read once, in the summary.
    let mut timeline = page.messages;
    timeline.retain(|message| covered.is_none_or(|up_to| message.seq > up_to));
    let model = inner
        .router
        .resolve_slot(
            SLOT_LANGUAGE,
            Some(&plan.companion_id),
            Modality::Language,
            plan.local_only,
        )
        .await?;
    // This turn has no place in its own history yet, and a turn that comes
    // after the message being answered cannot be part of it.
    let turns: Vec<(TurnRecord, Vec<TurnStepRecord>)> = inner
        .store
        .list_turns_with_steps(&plan.companion_id, covered)
        .await?
        .into_iter()
        .filter(|(turn, _)| {
            &turn.id != turn_id && said.is_none_or(|said| turn.after_seq < said.seq)
        })
        .collect();
    let history = history::project(
        &plan.companion_id,
        &timeline,
        &turns,
        covered,
        older_messages_missing,
        &model,
    );
    let input = ene_plugin_abi::hooks::BeforeTurnInput {
        companion_id: plan.companion_id.clone(),
        is_work_session: false,
        user_text: said.is_some().then(|| plan.text.clone()),
        recent_summary: summary.clone(),
        // What woke the companion when it was not the person, for recall only:
        // a stimulus that only reaches a local model is not news to keep.
        stimulus_text: (said.is_none() && !plan.local_only).then(|| plan.text.clone()),
        // The head acts on nothing but the conversation itself.
        context_scopes: Vec::new(),
    };
    let (static_prefixes, mut dynamic_tails) = inner.plugins.run_before_turn(&input, cancel).await;
    if plan.gesture_only {
        // Only a gesture will be shown, so the model is told before it answers
        // rather than after its words were thrown away.
        dynamic_tails.push((
            PluginId::from(KERNEL_NOTES),
            "（今回は言葉を出さず、仕草だけで応えます）".to_owned(),
        ));
    }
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
        history,
        timezone,
        body,
        shared_presence,
        tools,
        pinned_owners,
        static_prefixes,
        dynamic_tails,
    }))
}

/// The tools the head keeps: the built-in search and quiet deadline, and the
/// approved pinned ones, with the plugin that owns each pinned one.
fn head_tools(inner: &Arc<KernelInner>) -> (Vec<ToolDef>, BTreeMap<String, PluginId>) {
    let mut tools = vec![session_search_tool(), quiet_tool()];
    let mut owners = BTreeMap::new();
    for (plugin_id, tool) in inner.plugins.head_pinned_tools() {
        owners.insert(tool.name.clone(), plugin_id);
        tools.push(tool);
    }
    (tools, owners)
}

/// One of the two tools the head always keeps.
fn head_tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    risk: Risk,
) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title: LocalizedText::Plain(title.to_owned()),
        description: description.to_owned(),
        input_schema,
        exposure: ToolExposure::HeadPinned,
        risk,
        annotations: Some(risk.default_annotations()),
        command: false,
        external_io: false,
        timeout_ms: Some(3_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

fn session_search_tool() -> ToolDef {
    head_tool(
        SESSION_SEARCH,
        "過去の会話を検索",
        "自分のタイムラインから過去のやり取りを全文検索します。数字や固有名詞を確かめたいときに使います。",
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["query"]
        }),
        Risk::ReadOnly,
    )
}

/// The deadline a companion stays quiet until, read from the person's words.
fn quiet_tool() -> ToolDef {
    head_tool(
        QUIET,
        "静かにしておく期限",
        "利用者が「静かにして」「しばらく話しかけないで」など、自分から声をかけられるのを止めてほしいと言ったときに使います。期限までは、見守りや時間経過からの声かけを止めます。期限を言われなければ 2 時間にします。",
        json!({
            "type": "object",
            "properties": {
                "until": {
                    "type": "string",
                    "description": "静かにしておく期限。RFC 3339（例: 2026-01-02T21:00:00+09:00）か、ホストのタイムゾーンでの日時（例: 2026-01-02T21:00）"
                },
                "cancel": {
                    "type": "boolean",
                    "description": "true なら、静かにしておく期限を取り消す"
                }
            },
            "required": []
        }),
        Risk::Mutating,
    )
}

/// The parser for one reply, with the body the presence can show. The self-name
/// strip is armed only in a shared presence: there a reply may copy the history
/// label, and the strip would eat a reply that opens with a `[[expr:...]]` tag.
fn parser_for(prepared: &PreparedTurn) -> ExpressionParser {
    let catalog = (!prepared.body.is_empty()).then(|| prepared.body.clone());
    let self_name = prepared
        .shared_presence
        .then(|| prepared.companion.profile.name.clone());
    ExpressionParser::new(catalog, self_name)
}

fn prompt_for<'a>(
    plan: &'a TurnPlan,
    prepared: &'a PreparedTurn,
    now: &'a str,
) -> DialoguePrompt<'a> {
    DialoguePrompt {
        profile: &prepared.companion.profile,
        body: &prepared.body,
        now,
        summary: prepared.summary.as_deref(),
        history: &prepared.history.messages,
        static_prefixes: &prepared.static_prefixes,
        dynamic_tails: &prepared.dynamic_tails,
        latest: &plan.text,
    }
}

/// One reply's stream, split as it arrives and passed on as it is heard.
struct TurnSink {
    inner: Arc<KernelInner>,
    state: Mutex<StreamState>,
    turn_id: TurnId,
    /// Only a gesture is shown: the text the model writes goes nowhere, while
    /// the expressions it asks for still reach the presence.
    gesture_only: bool,
}

impl LanguageDeltaSink for TurnSink {
    fn on_text(&self, text: &str) {
        let chunk = {
            let mut state = self.state.lock();
            state.seen_text |= !text.is_empty();
            state.parser.push(text)
        };
        self.publish(chunk);
    }
}

impl TurnSink {
    fn publish(&self, chunk: ParsedChunk) {
        // Something is about to be shown, so the turn is talking rather than
        // thinking: the phase frame goes first.
        let shows =
            (!chunk.display.is_empty() && !self.gesture_only) || !chunk.expressions.is_empty();
        if shows && !std::mem::replace(&mut self.state.lock().speaking, true) {
            let turn_id = self.turn_id.clone();
            self.inner
                .with_state(|state| state.set_turn_phase(&turn_id, TurnPhase::Speaking));
        }
        if !chunk.display.is_empty() && !self.gesture_only {
            self.state.lock().display.push_str(&chunk.display);
            let turn_id = self.turn_id.clone();
            let text = chunk.display.clone();
            self.inner
                .with_state(|state| state.turn_text(&turn_id, &text));
        }
        if !chunk.expressions.is_empty() {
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
        std::mem::replace(&mut self.state.lock().seen_text, false)
    }
}

/// Builds this turn's prompt. Only the person's own input is recorded with the
/// turn: this turn's `dynamic_tail` is never written back.
fn open_prompt(context: &TurnContext<'_>) -> Vec<Message> {
    let now = now_in_timezone(&context.prepared.timezone);
    let mut messages = build_dialogue_messages(&prompt_for(context.plan, context.prepared, &now));
    append_images(&mut messages, &context.plan.blob_ids);
    messages
}

/// Streams the reply, running internal tools until the model answers in words.
async fn stream_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    messages: &mut Vec<Message>,
) -> KernelResult<Vec<ToolRun>> {
    let plan = context.plan;
    let prepared = context.prepared;
    let cancel = context.cancel;
    // The router resolves the slot again on every call, so a history that was
    // built for a local model stays on a local connection even when the
    // assignment moves to a cloud one in the middle of the turn.
    let local_only = plan.local_only || prepared.history.local_only;
    let mut runs = Vec::new();
    let mut retried = false;
    let mut round = 0;
    // The reason the final answer ended with, carried out of the loop so a
    // reply that never became visible can be told from a deliberate silence.
    let final_reason = 'rounds: loop {
        // The tool list stays in place and only the choice changes, so the
        // prefix cache survives the last round.
        let final_round = round == MAX_TOOL_ROUNDS;
        round += 1;
        let cache_prefix_end = (messages.len() >= 2).then(|| messages.len() - 2);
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
                    output_schema: None,
                    reasoning: None,
                    max_tokens: None,
                    temperature: None,
                    priority: ModelPriority::Interactive,
                    local_only,
                    cache_prefix_end,
                    sink: Some(Arc::clone(context.sink) as Arc<dyn LanguageDeltaSink>),
                },
                cancel,
            )
            .await;
        let (model, response) = match recalled {
            Ok(answer) => answer,
            // An expired reasoning signature looks like this: the signatures go
            // and the same call is sent once more
            // ([models](docs/design/models.md) 7-2).
            Err(error) if !retried && error.reason == ErrorReason::UnsupportedInput => {
                if !strip_native_history(messages) {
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
        // From here the round is the turn's own, so a reply cut off inside it
        // says which connection and model it was answering on.
        context.sink.state.lock().round_model =
            Some((model.connection.id.clone(), model.model_id.clone()));
        if !context.sink.take_streamed() && !response.text().is_empty() {
            context.sink.on_text(&response.text());
        }
        record_step(
            inner,
            context.sink,
            context.turn_id,
            TurnStepKind::Response,
            step_json(&response.message),
            Some(&model),
        )
        .await;
        let calls = response.tool_calls();
        if calls.is_empty() {
            break 'rounds response.finish_reason.clone();
        }
        if final_round {
            // The tools are already forbidden, so a call now is the model
            // choosing silence: answering nothing would look like a reply.
            if !context.emitted() {
                return Err(KernelError::unavailable(
                    "the model kept calling tools instead of answering",
                ));
            }
            break 'rounds response.finish_reason.clone();
        }
        messages.push(Message::Assistant(response.message.clone()));
        for call in &calls {
            let output = run_tool(inner, context, call, cancel).await;
            runs.push(ToolRun {
                name: call.function.name.as_str().to_owned(),
                arguments: call.function.arguments_value(),
                output: output.text.clone(),
            });
            let tool_message = tool_result_message(call, output);
            record_step(
                inner,
                context.sink,
                context.turn_id,
                TurnStepKind::ToolResult,
                step_json(&tool_message),
                Some(&model),
            )
            .await;
            messages.push(tool_message);
        }
    };
    // A model that spent its whole output limit before one visible word answered
    // nothing: fail, so the person's text comes back. A deliberate `[[silent]]`
    // answer still completes.
    if final_reason == Some(FinishReason::Length) && !context.emitted() {
        return Err(KernelError::unavailable(
            "the model used its whole output limit before answering",
        ));
    }
    Ok(runs)
}

/// The person's own input message, exactly as the model reads it: the text and
/// the images of the stimulus, each image named by its blob. The turn records
/// this one, so a later turn replays the question the way it was asked.
fn input_message(text: &str, blob_ids: &[BlobId]) -> Message {
    Message::User {
        content: std::iter::once(UserContent::text(text))
            .chain(blob_ids.iter().map(blob_reference))
            .collect(),
    }
}

/// Attaches the images of this stimulus to the latest input, which is the one
/// message they belong to.
fn append_images(messages: &mut [Message], blob_ids: &[BlobId]) {
    if blob_ids.is_empty() {
        return;
    }
    let Some(Message::User { content }) = messages.last_mut() else {
        return;
    };
    content.extend(blob_ids.iter().map(blob_reference));
}

/// Removes the provider items from every replayed answer, and answers whether
/// there was any to remove.
fn strip_native_history(messages: &mut [Message]) -> bool {
    let mut stripped = false;
    for message in messages.iter_mut() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        stripped |= assistant
            .content
            .iter()
            .any(|content| content.native_item().is_some());
        *assistant = crate::history::without_native(assistant);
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
/// The call is frozen before anything runs, so the audit records the call that
/// ran. A `head_pinned` tool runs straight away: it never leaves the machine, has
/// no command and the person approved it by name, so no `before_tool` hook is
/// asked. Any other name is refused here.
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
    let arguments = call.function.arguments_value();
    let owner = context.prepared.pinned_owners.get(name).cloned();
    let target = match &owner {
        Some(plugin_id) => CallTarget::Plugin {
            plugin_id: plugin_id.clone(),
        },
        None => CallTarget::Core,
    };
    let frozen = FrozenCall::new(target, name.to_owned(), arguments.clone(), scope);
    // Whether this turn answers the person's own words, which is what tells a
    // tool whether it acts for them.
    let asked_by_person = context.answering;
    // The definition the head was shown, so the audit of the run reads the call
    // that ran against the tool the model picked.
    let tool = context
        .prepared
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .cloned();
    let (outcome, refused) = match &owner {
        Some(_) => (
            match inner
                .plugins
                .call_tool(
                    PluginToolCall {
                        name: name.to_owned(),
                        arguments,
                        scope: Some(frozen.scope().clone()),
                        companion_id: Some(context.plan.companion_id.clone()),
                        asked_by_person,
                    },
                    cancel,
                )
                .await
            {
                Ok((_, output)) => output,
                Err(error) => failed(&error),
            },
            false,
        ),
        None if name == SESSION_SEARCH || name == QUIET => {
            (core_call(inner, context, call).await, false)
        }
        None => (
            failed(&KernelError::not_found(format!(
                "`{name}` is not a tool the head may call"
            ))),
            true,
        ),
    };
    // The audit outlives the turn: a stop that lands now must not lose the
    // entry of a call that already ran, so the hook is handed its own token.
    inner
        .plugins
        .run_after_tool(
            &AfterToolInput {
                call: frozen,
                outcome: if refused {
                    ToolOutcome::Denied
                } else if outcome.is_error && cancel.is_cancelled() {
                    ToolOutcome::Cancelled
                } else if outcome.is_error {
                    ToolOutcome::Failed
                } else {
                    ToolOutcome::Succeeded
                },
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                summary: Some(outcome.text.chars().take(200).collect()),
                tool,
                answer: None,
            },
            &CancellationToken::new(),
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
    let arguments = call.function.arguments_value();
    let output = match call.function.name.as_str() {
        QUIET => quiet(inner, context, &arguments).await,
        _ => session_search(inner, context.plan, &arguments).await,
    };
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

/// Sets or clears how long this companion stays quiet. Only a turn that answers
/// the person's own words may: a schedule or an observation must never decide on
/// its own that the proactive side stops.
async fn quiet(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    arguments: &Value,
) -> KernelResult<String> {
    let plan = context.plan;
    if !context.answering {
        return Err(KernelError::forbidden(
            "静かにする期限は、利用者本人の発言に答えるターンでだけ決められます。",
        ));
    }
    let now = Timestamp::now();
    if arguments
        .get("cancel")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        crate::quiet::set(&inner.store, &plan.companion_id, None).await?;
        return Ok("静かにしておく期限を取り消しました。".to_owned());
    }
    let timezone = settings::load(&inner.store).await?.timezone;
    let until = match arguments.get("until").and_then(Value::as_str) {
        Some(until) => crate::quiet::deadline(until, &timezone, now)?,
        None => crate::quiet::default_deadline(now),
    };
    crate::quiet::set(&inner.store, &plan.companion_id, Some(until)).await?;
    Ok(format!(
        "{} までは静かにしています。",
        crate::quiet::show_in(&timezone, until)
    ))
}

/// Ends one turn: the text it showed, its record and its reply, in one place.
///
/// Every end goes through here, so what the person already saw is kept. The
/// record and the reply are written in one transaction: a turn that cannot close
/// its record reports a failure rather than a reply nobody saved.
async fn finish(
    inner: Arc<KernelInner>,
    plan: &TurnPlan,
    turn_id: &TurnId,
    said: Option<Arc<StoredMessage>>,
    shown: Option<(&PreparedTurn, &Arc<TurnSink>)>,
    cut: Cut,
) -> TurnEnd {
    let completed = cut.completed();
    // Only a normal finish shows what the parser still holds; a turn cut off in
    // the middle of a word keeps exactly the text already on the screen.
    if completed && let Some((_, sink)) = shown {
        sink.flush();
    }
    let (text, silent) = match shown {
        Some((_, sink)) => {
            let state = sink.state.lock();
            (state.display.clone(), state.parser.is_silent())
        }
        None => (String::new(), false),
    };
    let spoke = !text.trim().is_empty();
    // Whether this turn answers the person's own words, which the reply names.
    let answering = said.is_some();
    let retracted_text = retract_unanswered(&inner, plan, said, &cut, spoke).await;
    let (phase, failure, reason) = match &cut {
        Cut::Complete(_) => (TurnPhase::Completed, None, None),
        Cut::Stopped => (TurnPhase::Stopped, None, None),
        Cut::Failed(error) => (
            TurnPhase::Failed,
            Some(TurnFailure {
                reason: error.reason,
                retracted_text,
            }),
            Some(error.message.clone()),
        ),
    };
    let reply = match shown {
        Some((prepared, sink)) if spoke && !silent => Some(new_reply(
            &inner,
            plan,
            (prepared, sink),
            &text,
            &cut,
            answering,
        )),
        _ => None,
    };
    let step = match shown {
        Some((_, sink)) if !completed => cutoff_step(turn_id, sink),
        _ => None,
    };
    let record = TurnEnding {
        turn_id: turn_id.clone(),
        state: phase_word(phase).to_owned(),
        failure_reason: reason,
        ended_at: now_iso8601(),
        step,
        reply,
    };
    let (phase, failure) = write_end(&inner, plan, &record, phase, failure).await;
    if let Cut::Failed(error) = &cut {
        tracing::warn!(reason = %error, companion = %plan.companion_id, "the turn failed");
        if error.reason == ErrorReason::ContextOverflow {
            // The answer did not fit the model, so the older history is folded
            // now rather than waiting for the soft thresholds.
            crate::compact::spawn(inner.clone(), plan.companion_id.clone(), true);
        }
    }
    if phase == TurnPhase::Completed {
        crate::compact::spawn(inner.clone(), plan.companion_id.clone(), false);
    }
    TurnEnd {
        phase,
        failure,
        spoke,
    }
}

/// Writes the end of one turn, and answers what the person is told about it.
async fn write_end(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    record: &TurnEnding,
    phase: TurnPhase,
    failure: Option<TurnFailure>,
) -> (TurnPhase, Option<TurnFailure>) {
    match inner.store.end_turn(record).await {
        Ok(saved) => {
            if let Some(message) = saved {
                inner.with_state(|state| state.message_saved(&message));
            }
            (phase, failure)
        }
        Err(error) => {
            // The reply was shown but not stored, so this is not a completed
            // turn. The text itself never goes into the log.
            tracing::warn!(
                %error,
                companion = %plan.companion_id,
                "the end of the turn was not written"
            );
            if phase == TurnPhase::Completed {
                (
                    TurnPhase::Failed,
                    Some(TurnFailure {
                        reason: ErrorReason::Internal,
                        retracted_text: None,
                    }),
                )
            } else {
                (phase, failure)
            }
        }
    }
}

/// Takes the person's words back out of the timeline, when the turn never showed
/// anything, so they can be sent again.
///
/// Only the last turn that could answer them may, and a redelivered news turn
/// takes nothing back: it already failed in front of the person once.
async fn retract_unanswered(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    said: Option<Arc<StoredMessage>>,
    cut: &Cut,
    spoke: bool,
) -> Option<String> {
    if !matches!(cut, Cut::Failed(_)) || spoke || plan.redelivery {
        return None;
    }
    // The job holds the last handle on the words, so this only answers `Some`
    // while no other turn can still answer them.
    let said = said.and_then(Arc::into_inner)?;
    let retracted = retract(inner, &said).await;
    if retracted.is_some() {
        // A message that was on the timeline is gone, so the epoch moved on.
        inner.with_state(super::state::CoreState::message_retracted);
    }
    retracted
}

/// The step a turn cut off inside a model round appends: the part of what it
/// showed that no recorded round holds yet, as a plain answer. Unfinished
/// reasoning and tool calls are not recorded, so the record says exactly what
/// the person heard.
fn cutoff_step(turn_id: &TurnId, sink: &TurnSink) -> Option<TurnStepRecord> {
    let state = sink.state.lock();
    let tail = state
        .display
        .get(state.recorded..)
        .unwrap_or_default()
        .to_owned();
    if tail.trim().is_empty() {
        return None;
    }
    let (connection_id, model) = match &state.round_model {
        Some((connection_id, model)) => (Some(connection_id.clone()), Some(model.clone())),
        None => (None, None),
    };
    Some(TurnStepRecord {
        turn_id: turn_id.clone(),
        position: state.position + 1,
        kind: TurnStepKind::Response,
        parts_json: step_json(&AssistantMessage::new(vec![AssistantContent::text(tail)])),
        connection_id,
        model,
    })
}

/// The reply of one turn as it is stored, with everyone who witnessed it.
fn new_reply(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    shown: (&PreparedTurn, &TurnSink),
    text: &str,
    cut: &Cut,
    answering: bool,
) -> (NewMessage, Vec<CompanionId>) {
    let (prepared, sink) = shown;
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
    let runs: &[ToolRun] = match cut {
        Cut::Complete(runs) => runs,
        _ => &[],
    };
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
    // Only a turn that answers the person's own words names their utterance
    // and their device; one another stimulus woke carries neither.
    let (origin_utterance_id, origin_client_id) = if answering {
        (
            Some(plan.utterance_id.clone()),
            Some(plan.client_id.clone()),
        )
    } else {
        (None, None)
    };
    let message = NewMessage {
        id: MessageId::new_uuid(),
        speaker_kind: SpeakerKind::Companion,
        companion_id: Some(plan.companion_id.clone()),
        speaker_name: prepared.companion.profile.name.clone(),
        turn_id: Some(sink.turn_id.clone()),
        origin_utterance_id,
        origin_client_id,
        input: None,
        text: text.to_owned(),
        attachments_json: "[]".to_owned(),
        interrupted: !cut.completed(),
        internal_tool_json,
        created_at: now_iso8601(),
    };
    (message, witnesses)
}

/// Takes an unanswered message back out of the timeline of everyone who
/// witnessed it, and answers the text the person may resend. Only a trailing
/// message is retracted: one another turn already answered stays.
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
