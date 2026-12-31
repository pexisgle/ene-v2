//! The pure core state machine: clients, exclusive companion residency, active
//! turns and the frames every connection is told about. Every method is
//! synchronous, and a transition sends its own frames under the state lock, so
//! the order a connection sees equals the order the state went through.
//!
//! The structs and the frame channel live here; the transitions are split by
//! domain into the submodules beside this file: [`residency`] holds who is
//! connected and where each companion lives, [`turns`] holds the turns in
//! flight and the history notifications, and [`payload`] maps the state onto
//! the protocol payloads the frames carry.

mod payload;
mod residency;
mod turns;

pub use payload::chat_payload;
pub(crate) use payload::{attachments_of, check_urgency};

use crate::resident::clock::now_millis;
use ene_domain::{
    id::{ClientId, CompanionId, TurnId},
    types::{BodyCatalog, ClientRole},
};
use ene_protocol::control::{ActiveTurnState, ServerControlMessage};
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::broadcast;

#[cfg(test)]
use ene_domain::safety::Stimulus;
#[cfg(test)]
use ene_protocol::control::{TurnDeltaPayload, TurnPhase};

/// How many frames a connection may fall behind before it is asked to
/// reconnect.
pub const FRAME_CAPACITY: usize = 512;

/// One frame the kernel sends, and the one connection that may see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// The connection it is for; `None` means every connection.
    pub to: Option<ClientId>,
    pub message: ServerControlMessage,
}

/// One `hello` / `client.update` declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientHello {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    /// The body capabilities the client declares, when it is a presence.
    pub presence: Option<BodyCatalog>,
    /// Whether the client holds the `node` role.
    pub node: bool,
}

/// A client holding the `presence` role.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectedPresence {
    pub client_id: ClientId,
    pub label: String,
    pub body: BodyCatalog,
}

/// Where one companion currently lives, and how many times it has moved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompanionResidency {
    pub presence_client_id: Option<ClientId>,
    pub presence_epoch: u64,
    pub dismissed: bool,
}

/// One turn in flight: what the snapshot draws, plus the device the person
/// spoke from, which only `turn.state` carries.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningTurn {
    pub state: ActiveTurnState,
    pub origin_client_id: Option<ClientId>,
}

/// The pure core state: who is connected, where each companion lives, and which
/// turns are in flight.
#[derive(Debug)]
pub struct CoreState {
    presences: BTreeMap<ClientId, ConnectedPresence>,
    nodes: BTreeSet<ClientId>,
    residency: BTreeMap<CompanionId, CompanionResidency>,
    round_robin: BTreeMap<ClientId, usize>,
    active_turns: BTreeMap<TurnId, RunningTurn>,
    /// Moves on whenever messages disappear, so a client that missed one knows
    /// to read its history again.
    history_epoch: u64,
    frames: broadcast::Sender<Frame>,
}

impl CoreState {
    /// An empty state, sending its frames on `frames`. The epoch starts from
    /// the clock, so a restart moves it on without a migration.
    pub fn new(frames: broadcast::Sender<Frame>) -> Self {
        Self {
            presences: BTreeMap::new(),
            nodes: BTreeSet::new(),
            residency: BTreeMap::new(),
            round_robin: BTreeMap::new(),
            active_turns: BTreeMap::new(),
            history_epoch: now_millis(),
            frames,
        }
    }

    /// The epoch of the history: it moves on whenever messages disappear.
    pub fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    /// A receiver for the frames from now on.
    pub fn frames(&self) -> broadcast::Receiver<Frame> {
        self.frames.subscribe()
    }

    /// Sends one frame to the connection it is for.
    fn send(&self, to: Option<ClientId>, message: ServerControlMessage) {
        if self.frames.send(Frame { to, message }).is_err() {
            tracing::debug!("no connection is listening for kernel frames");
        }
    }

    /// Sends one frame to every connection.
    pub fn announce(&self, message: ServerControlMessage) {
        self.send(None, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::{id::UtteranceId, safety::StimulusKind, types::Urgency};

    /// A state and the frames it sends.
    fn state() -> (CoreState, broadcast::Receiver<Frame>) {
        let (frames, receiver) = broadcast::channel(64);
        (CoreState::new(frames), receiver)
    }

    fn hello(client_id: &str) -> ClientHello {
        ClientHello {
            client_id: ClientId::from(client_id),
            label: client_id.to_owned(),
            roles: vec![ClientRole::Presence],
            presence: Some(BodyCatalog::default()),
            node: false,
        }
    }

    fn stimulus(kind: StimulusKind, urgency: Urgency) -> Stimulus {
        Stimulus {
            id: "m1".to_owned(),
            kind,
            urgency,
            source_client_id: None,
            target_companion_id: None,
            text: Some("hello".to_owned()),
            attachments: Vec::new(),
            blob_ids: Vec::new(),
            local_only: false,
            expires_at: None,
            metadata: BTreeMap::new(),
        }
    }

    fn holds(state: &CoreState, companion_id: &str) -> (Option<ClientId>, bool) {
        let residency = state
            .residency_of(&CompanionId::from(companion_id))
            .expect("the companion is known");
        (residency.presence_client_id.clone(), residency.dismissed)
    }

    /// Every frame waiting on the channel, in the order they were sent.
    fn drained(receiver: &mut broadcast::Receiver<Frame>) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn a_called_companion_moves_and_never_splits() {
        let (mut state, mut frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.set_client(&hello("desk"));
        state.set_client(&hello("phone"));
        drained(&mut frames);

        assert_eq!(state.companions_on(&ClientId::from("phone")), Vec::new());
        let epoch = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("presence may call");
        assert_eq!(epoch, 2);
        assert_eq!(state.companions_on(&ClientId::from("desk")), Vec::new());
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );

        let sent = drained(&mut frames);
        assert!(
            sent.iter().any(|frame| matches!(
                &frame.message,
                ServerControlMessage::StatePresences { presences, .. }
                    if presences.iter().any(|presence| presence.client_id == ClientId::from("phone")
                        && presence.active_companion_ids == vec![CompanionId::from("ene")])
            )),
            "the move is told to every connection: {sent:#?}"
        );
    }

    #[test]
    fn an_unheld_companion_lands_on_the_next_presence_and_no_other() {
        // (case, the companion is held by, what the desk must get)
        let cases = [
            ("held by a phone that is away", Some("phone"), false),
            ("held by nobody", None, true),
            ("a node-only client", Some("node"), false),
        ];
        for (case, holder, lands) in cases {
            let (mut state, _frames) = state();
            let node_only = holder == Some("node");
            state.set_residency(
                CompanionId::from("ene"),
                holder.map(ClientId::from),
                2,
                false,
            );
            let mut desk = hello("desk");
            let client = match node_only {
                true => {
                    desk.presence = None;
                    desk.node = true;
                    desk.roles = vec![ClientRole::Node];
                    ClientId::from("desk")
                }
                false => ClientId::from("desk"),
            };
            state.set_client(&desk);
            state.set_client(&hello("phone"));

            let placed = state.place_companion_if_unheld(&client, &CompanionId::from("ene"));

            assert_eq!(placed, lands, "{case}");
            if lands {
                assert_eq!(
                    state.companions_on(&ClientId::from("desk")),
                    vec![CompanionId::from("ene")],
                    "{case}: the desk gets it"
                );
                assert_eq!(
                    state
                        .residency_of(&CompanionId::from("ene"))
                        .map(|residency| residency.presence_epoch),
                    Some(3),
                    "{case}: only a handoff moves the epoch"
                );
                assert_eq!(
                    state.companions_on(&ClientId::from("phone")),
                    Vec::new(),
                    "{case}: and no other presence keeps a copy"
                );
            }
        }
    }
    #[test]
    fn dismissing_keeps_a_companion_off_every_presence_until_called() {
        let (mut state, _frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.set_client(&hello("desk"));

        let epoch = state
            .dismiss_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the holder may dismiss");
        assert_eq!(epoch, 2);
        assert_eq!(holds(&state, "ene"), (None, true));

        state.set_client(&hello("phone"));
        assert_eq!(state.companions_on(&ClientId::from("phone")), Vec::new());

        state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("calling revives it");
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );
        assert!(
            !state
                .residency_of(&CompanionId::from("ene"))
                .expect("held")
                .dismissed
        );
    }

    #[test]
    fn a_dismissed_companion_cannot_be_dismissed_by_a_stranger() {
        let (mut state, _frames) = state();
        state.set_client(&hello("desk"));
        state.set_client(&hello("phone"));
        let error = state
            .dismiss_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect_err("nobody holds it");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::NotPresent);
    }

    #[test]
    fn disconnecting_frees_the_companion_without_dismissing_it() {
        let (mut state, _frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            7,
            false,
        );
        state.set_client(&hello("desk"));
        assert!(state.vacate_companion(&ClientId::from("desk"), &CompanionId::from("ene")));
        assert!(
            !state.vacate_companion(&ClientId::from("phone"), &CompanionId::from("ene")),
            "a companion is only freed by the presence it is on"
        );
        state.disconnect_client(&ClientId::from("desk"));

        let freed = state.residency_of(&CompanionId::from("ene")).expect("held");
        assert_eq!(freed.presence_client_id, None);
        assert!(!freed.dismissed);
        assert_eq!(freed.presence_epoch, 7, "only a handoff moves the epoch");
    }

    #[test]
    fn the_erasure_moves_the_history_epoch_and_names_what_went() {
        let (mut state, mut frames) = state();
        let start = state.history_epoch();
        assert!(start > 1_600_000_000_000, "the epoch starts from the clock");

        state.history_erased(Some(&CompanionId::from("ene")));
        assert_eq!(state.history_epoch(), start + 1);
        state.message_retracted();
        assert_eq!(state.history_epoch(), start + 2);

        let sent = drained(&mut frames);
        assert_eq!(sent.len(), 1, "a retraction only moves the epoch");
        assert!(matches!(
            &sent[0].message,
            ServerControlMessage::HistoryErased {
                companion_id: Some(companion_id)
            } if companion_id.as_str() == "ene"
        ));
    }

    #[test]
    fn a_stimulus_may_not_be_more_urgent_than_its_kind() {
        assert!(
            check_urgency(&stimulus(StimulusKind::UserText, Urgency::Interrupt)).is_ok(),
            "the person's own words always interrupt"
        );
        for kind in [
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
        ] {
            assert!(
                check_urgency(&stimulus(kind, kind.max_urgency())).is_ok(),
                "{kind:?} at its own maximum"
            );
            let error = check_urgency(&stimulus(kind, Urgency::Interrupt))
                .expect_err("that kind may not interrupt");
            assert_eq!(error.reason, ene_domain::types::ErrorReason::InvalidInput);
            assert_eq!(error.field.as_deref(), Some("urgency"));
        }
    }

    #[test]
    fn calling_a_mid_reply_companion_hands_the_turn_over_instead_of_stopping_it() {
        let (mut state, mut frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.set_client(&hello("desk"));
        state.set_client(&hello("phone"));
        let utterance_id = UtteranceId::new_uuid();
        let turn = RunningTurn {
            state: ActiveTurnState {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::new_uuid(),
                origin_utterance_id: Some(utterance_id.clone()),
                phase: TurnPhase::Speaking,
                buffered_text: String::new(),
            },
            origin_client_id: Some(ClientId::from("desk")),
        };
        let turn_id = turn.state.turn_id.clone();
        state.begin_turn(turn);
        state.turn_text(&turn_id, "途中まで話した");
        drained(&mut frames);

        let epoch = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("the phone calls the companion");
        assert_eq!(epoch, 2);

        let running = state
            .active_turns()
            .into_iter()
            .find(|turn| turn.companion_id == CompanionId::from("ene"))
            .expect("the turn keeps running");
        assert_eq!(running.phase, TurnPhase::Speaking, "no phase was forced");
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );

        // The new presence redraws the reply: first a cleared display, then the
        // text the turn had already shown, and both only to that presence.
        let sent = drained(&mut frames);
        let deltas: Vec<&TurnDeltaPayload> = sent
            .iter()
            .filter_map(|frame| match &frame.message {
                ServerControlMessage::TurnDelta(delta) => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 2, "{sent:#?}");
        assert!(deltas[0].cleared, "the display is cleared first");
        assert_eq!(deltas[1].text, "途中まで話した");
        assert_eq!(deltas[1].origin_utterance_id, Some(utterance_id));
        assert!(
            sent.iter().all(|frame| match &frame.message {
                ServerControlMessage::TurnDelta(_) => {
                    frame.to == Some(ClientId::from("phone"))
                }
                _ => frame.to.is_none(),
            }),
            "the redraw goes to the new presence alone: {sent:#?}"
        );
    }

    #[test]
    fn calling_a_companion_that_is_not_replying_hands_nothing_over() {
        let (mut state, mut frames) = state();
        state.set_client(&hello("desk"));
        drained(&mut frames);
        let epoch = state
            .call_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the desk calls its companion");
        assert_eq!(epoch, 1);
        assert!(
            drained(&mut frames)
                .iter()
                .all(|frame| !matches!(frame.message, ServerControlMessage::TurnDelta(_))),
            "nothing of a reply is drawn when none is running"
        );
    }
}
