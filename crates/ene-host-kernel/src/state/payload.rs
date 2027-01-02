//! The pure protocol payloads the state frames carry: how a running turn, a
//! stored message and a stimulus map onto the `ene-protocol` types. Nothing
//! here reads or changes the state itself.

use super::RunningTurn;
use crate::error::{KernelError, KernelResult};
use ene_domain::{
    safety::{Attachment, Stimulus, StimulusKind},
    types::SpeakerKind,
};
use ene_protocol::control::{
    ChatMessagePayload, MessageCause, MessageInput, TurnDeltaPayload, TurnFailure, TurnStatePayload,
};
use ene_store::timeline::StoredMessage;

/// One frame of a running turn: the text it just showed, or the clear a new
/// presence starts from.
pub(super) fn turn_delta(turn: &RunningTurn, text: String, cleared: bool) -> TurnDeltaPayload {
    TurnDeltaPayload {
        companion_id: turn.state.companion_id.clone(),
        turn_id: turn.state.turn_id.clone(),
        origin_utterance_id: turn.state.origin_utterance_id.clone(),
        text,
        cleared,
    }
}

/// No stimulus may ask for more urgency than its kind allows (`docs/api.md`
/// 3-4).
pub(crate) fn check_urgency(stimulus: &Stimulus) -> KernelResult<()> {
    if stimulus.urgency.rank() <= stimulus.kind.max_urgency().rank() {
        return Ok(());
    }
    Err(KernelError::invalid(
        "urgency",
        format!(
            "{:?} may not be more urgent than {:?}",
            stimulus.kind,
            stimulus.kind.max_urgency()
        ),
    ))
}

/// The `turn.state` frame one running turn is shown as. The utterance and the
/// device are carried only when the turn answers the person's own words.
pub(super) fn turn_state(turn: &RunningTurn, failure: Option<TurnFailure>) -> TurnStatePayload {
    TurnStatePayload {
        companion_id: turn.state.companion_id.clone(),
        turn_id: turn.state.turn_id.clone(),
        origin_utterance_id: turn.state.origin_utterance_id.clone(),
        origin_client_id: turn.origin_client_id.clone(),
        phase: turn.state.phase,
        failure,
    }
}

/// One message as both the live stream and `/v1/history` name it.
pub fn chat_payload(message: &StoredMessage) -> ChatMessagePayload {
    ChatMessagePayload {
        id: message.id.clone(),
        seq: u64::try_from(message.seq).unwrap_or_default(),
        speaker_kind: message.speaker_kind,
        companion_id: message.companion_id.clone(),
        speaker_name: Some(message.speaker_name.clone()).filter(|name| !name.is_empty()),
        turn_id: message.turn_id.clone(),
        cause: message_cause(message),
        origin_utterance_id: message.origin_utterance_id.clone(),
        origin_client_id: message.origin_client_id.clone(),
        witness_companion_ids: message.witness_companion_ids.clone(),
        input: message.input.as_deref().and_then(message_input),
        text: message.text.clone(),
        attachments: attachments_of(&message.attachments_json),
        interrupted: message.interrupted,
        created_at: message.created_at.clone(),
    }
}

/// The display heading above a companion message that was not prompted by
/// the person's own words.
fn message_cause(message: &StoredMessage) -> Option<MessageCause> {
    if message.speaker_kind != SpeakerKind::Companion {
        return None;
    }
    let raw_kind = message.cause_kind.as_deref()?;
    let kind = crate::stimulus_kind_from_name(raw_kind)?;
    if kind == StimulusKind::UserText {
        return None;
    }
    Some(MessageCause {
        kind,
        label: message.cause_label.clone().unwrap_or_default(),
    })
}

/// How the person's message reached the host, when the column says it.
fn message_input(input: &str) -> Option<MessageInput> {
    match input {
        "typed" => Some(MessageInput::Typed),
        "voice" => Some(MessageInput::Voice),
        _ => None,
    }
}

/// The attachments one stored row carries, or none when the column is not a
/// list this host understands.
pub(crate) fn attachments_of(attachments_json: &str) -> Vec<Attachment> {
    serde_json::from_str(attachments_json).unwrap_or_default()
}
