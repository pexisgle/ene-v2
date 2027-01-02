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
//!
//! The parts live in the submodules beside this file: [`prepare`] reads
//! everything one turn needs before the model is called and builds the prompt,
//! [`stream`] streams the reply and runs the internal tool loop, [`tools`] runs
//! one internal tool call, and [`finish`] ends the turn. [`prompt`] projects the
//! four prompt layers, [`history`] replays the recorded turns into it, and
//! [`compact`] folds the older half of the history into the summary behind the
//! conversation.

pub(crate) mod compact;
mod finish;
pub(crate) mod history;
mod prepare;
pub mod prompt;
mod stream;
mod tools;

use self::history::ProjectedHistory;
use crate::{
    KernelInner,
    error::{KernelError, KernelResult},
    gesture_only,
    models::ResolvedModel,
    resident::clock::now_iso8601,
    stimulus_kind_name, stimulus_text, word,
};
use ene_domain::{
    expression::ExpressionParser,
    id::{BlobId, ClientId, CompanionId, ConnectionId, PluginId, TurnId, UtteranceId},
    safety::{Stimulus, StimulusKind},
    types::{BodyCatalog, ToolDef},
};
use ene_plugin_abi::model::Message;
use ene_protocol::control::{TurnFailure, TurnPhase};
use ene_store::{
    timeline::StoredMessage,
    turns::{NewTurn, TurnEnding, TurnMessage, TurnStepKind, TurnStepRecord},
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use tokio_util::sync::CancellationToken;

use finish::finish;
use prepare::{open_prompt, parser_for, prepare};
use stream::{TurnSink, input_message, stream_reply};

/// The built-in past-conversation search the head always keeps.
const SESSION_SEARCH: &str = "session_search";
/// The built-in quiet deadline the head always keeps.
const QUIET: &str = "quiet";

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
