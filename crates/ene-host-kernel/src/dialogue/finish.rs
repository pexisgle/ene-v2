//! The end of one turn: the text it showed, its record and its reply, written
//! in one place so that whatever the person was already shown is kept.

use super::stream::TurnSink;
use super::{Cut, PreparedTurn, ToolRun, TurnEnd, TurnPlan, phase_word, step_json};
use crate::{KernelInner, resident::clock::now_iso8601};
use ene_domain::{
    id::{CompanionId, MessageId, TurnId},
    types::{ErrorReason, SpeakerKind},
};
use ene_plugin_abi::model::{AssistantContent, AssistantMessage};
use ene_protocol::control::{TurnFailure, TurnPhase};
use ene_store::{
    timeline::{NewMessage, StoredMessage},
    turns::{TurnEnding, TurnStepKind, TurnStepRecord},
};
use serde_json::json;
use std::sync::Arc;

/// Ends one turn: the text it showed, its record and its reply, in one place.
///
/// Every end goes through here, so what the person already saw is kept. The
/// record and the reply are written in one transaction: a turn that cannot close
/// its record reports a failure rather than a reply nobody saved.
pub(super) async fn finish(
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
            super::compact::spawn(inner.clone(), plan.companion_id.clone(), true);
        }
    }
    if phase == TurnPhase::Completed {
        super::compact::spawn(inner.clone(), plan.companion_id.clone(), false);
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
        inner.with_state(crate::state::CoreState::message_retracted);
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
