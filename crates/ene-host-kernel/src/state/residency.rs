//! The client and residency half of the core state: who is connected, where
//! each companion lives, and the frames those transitions send.

use super::payload::turn_delta;
use super::{ClientHello, CompanionResidency, ConnectedPresence, CoreState};
use crate::error::{KernelError, KernelResult};
use ene_domain::{
    id::{ClientId, CompanionId},
    types::ClientRole,
};
use ene_protocol::control::{PresenceState, ServerControlMessage};

impl CoreState {
    /// Every connected presence with the companions it currently holds.
    pub fn presence_states(&self) -> Vec<PresenceState> {
        self.presences
            .values()
            .map(|presence| PresenceState {
                client_id: presence.client_id.clone(),
                label: presence.label.clone(),
                roles: self.roles_of(&presence.client_id),
                active_companion_ids: self.companions_on(&presence.client_id),
                connected: true,
            })
            .collect()
    }

    /// Tells every connection where the companions are.
    fn send_presences(&self) {
        self.send(
            None,
            ServerControlMessage::StatePresences {
                presences: self.presence_states(),
            },
        );
    }

    /// Registers what a client declares. A reconnect never takes a companion
    /// away from the presence the person last called it to.
    pub fn set_client(&mut self, hello: &ClientHello) {
        self.store_presence(hello);
        self.store_node(hello);
        self.send_presences();
    }

    /// Forgets a client. The companions that were on it keep their timeline and
    /// become placeable again, without being dismissed.
    pub fn disconnect_client(&mut self, client_id: &ClientId) {
        self.presences.remove(client_id);
        self.nodes.remove(client_id);
        self.send_presences();
    }

    /// Gives one companion that no presence holds to this presence, answering
    /// whether it moved.
    pub fn place_companion_if_unheld(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> bool {
        if !self.presences.contains_key(client_id) {
            return false;
        }
        let Some(residency) = self.residency.get_mut(companion_id) else {
            return false;
        };
        if residency.presence_client_id.is_some() || residency.dismissed {
            return false;
        }
        residency.presence_client_id = Some(client_id.clone());
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        self.send_presences();
        true
    }

    /// Frees one companion from a presence that went away, answering whether it
    /// was still there.
    pub fn vacate_companion(&mut self, client_id: &ClientId, companion_id: &CompanionId) -> bool {
        let Some(residency) = self.residency.get_mut(companion_id) else {
            return false;
        };
        if residency.presence_client_id.as_ref() != Some(client_id) {
            return false;
        }
        residency.presence_client_id = None;
        self.send_presences();
        true
    }

    /// Moves a companion to the presence the person just called it to, and
    /// answers the new presence generation. A reply in flight is never cut short:
    /// the new presence clears its display and draws what was already produced.
    pub fn call_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.presences.contains_key(client_id) {
            return Err(KernelError::not_present(format!(
                "{client_id} is not connected as a presence"
            )));
        }
        let residency = self.residency.entry(companion_id.clone()).or_default();
        residency.presence_client_id = Some(client_id.clone());
        residency.dismissed = false;
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        let epoch = residency.presence_epoch;
        self.send_presences();
        self.draw_running_turn(client_id, companion_id);
        Ok(epoch)
    }

    /// Draws what the running turn had already shown: the display is cleared
    /// first, then the text so far, so the new device ends up with exactly the
    /// reply being written.
    fn draw_running_turn(&self, client_id: &ClientId, companion_id: &CompanionId) {
        let Some(turn) = self
            .active_turns
            .values()
            .find(|turn| &turn.state.companion_id == companion_id)
        else {
            return;
        };
        let cleared = turn_delta(turn, String::new(), true);
        let shown = turn_delta(turn, turn.state.buffered_text.clone(), false);
        self.send(
            Some(client_id.clone()),
            ServerControlMessage::TurnDelta(cleared),
        );
        if !shown.text.is_empty() {
            self.send(
                Some(client_id.clone()),
                ServerControlMessage::TurnDelta(shown),
            );
        }
    }

    /// Puts a companion to rest: it appears on no presence until called again.
    pub fn dismiss_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        let residency = self.residency.entry(companion_id.clone()).or_default();
        if residency.presence_client_id.as_ref() != Some(client_id) {
            return Err(KernelError::not_present(format!(
                "{companion_id} is not on {client_id}"
            )));
        }
        residency.presence_client_id = None;
        residency.dismissed = true;
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        let epoch = residency.presence_epoch;
        self.send_presences();
        Ok(epoch)
    }

    /// Sets where a companion lives without sending anything, for loading the
    /// stored state at startup.
    pub fn set_residency(
        &mut self,
        companion_id: CompanionId,
        presence_client_id: Option<ClientId>,
        presence_epoch: u64,
        dismissed: bool,
    ) {
        self.residency.insert(
            companion_id,
            CompanionResidency {
                presence_client_id,
                presence_epoch,
                dismissed,
            },
        );
    }

    /// Where one companion lives now.
    pub fn residency_of(&self, companion_id: &CompanionId) -> Option<&CompanionResidency> {
        self.residency.get(companion_id)
    }

    /// Picks one companion from `candidates` on `client_id` in round-robin
    /// order, advancing the cursor for the next unaddressed message.
    pub fn pick_round_robin(
        &mut self,
        client_id: &ClientId,
        candidates: &[CompanionId],
    ) -> Option<CompanionId> {
        if candidates.is_empty() {
            return None;
        }
        let cursor = self.round_robin.entry(client_id.clone()).or_insert(0);
        let picked = candidates[*cursor % candidates.len()].clone();
        *cursor = (*cursor + 1) % candidates.len();
        Some(picked)
    }

    /// The companions currently shown on one presence, in id order.
    pub fn companions_on(&self, client_id: &ClientId) -> Vec<CompanionId> {
        self.residency
            .iter()
            .filter(|(_, residency)| residency.presence_client_id.as_ref() == Some(client_id))
            .map(|(companion_id, _)| companion_id.clone())
            .collect()
    }

    /// The presence one companion is on now.
    pub fn presence_of(&self, companion_id: &CompanionId) -> Option<&ConnectedPresence> {
        let client_id = self
            .residency_of(companion_id)?
            .presence_client_id
            .as_ref()?;
        self.presences.get(client_id)
    }

    /// Every connected presence, in client id order.
    pub fn presences(&self) -> impl Iterator<Item = &ConnectedPresence> {
        self.presences.values()
    }

    /// Which roles one client holds right now.
    pub fn roles_of(&self, client_id: &ClientId) -> Vec<ClientRole> {
        let mut roles = Vec::new();
        if self.presences.contains_key(client_id) {
            roles.push(ClientRole::Presence);
        }
        if self.nodes.contains(client_id) {
            roles.push(ClientRole::Node);
        }
        roles
    }

    /// Forgets a companion that was deleted, and tells every connection that
    /// its history is gone.
    pub fn delete_companion(&mut self, companion_id: &CompanionId) {
        self.residency.remove(companion_id);
        self.history_erased(Some(companion_id));
        self.send_presences();
    }

    /// The presence one companion is drawn on right now.
    fn holder(&self, companion_id: &CompanionId) -> Option<ClientId> {
        self.residency.get(companion_id)?.presence_client_id.clone()
    }

    /// Sends one frame to the presence that holds a companion, and to nobody
    /// while it is on none.
    pub(super) fn send_to_holder(&self, companion_id: &CompanionId, message: ServerControlMessage) {
        if let Some(client_id) = self.holder(companion_id) {
            self.send(Some(client_id), message);
        }
    }

    fn store_presence(&mut self, hello: &ClientHello) {
        let Some(body) = &hello.presence else {
            self.presences.remove(&hello.client_id);
            return;
        };
        self.presences.insert(
            hello.client_id.clone(),
            ConnectedPresence {
                client_id: hello.client_id.clone(),
                label: hello.label.clone(),
                body: body.clone(),
            },
        );
    }

    fn store_node(&mut self, hello: &ClientHello) {
        if !hello.node {
            self.nodes.remove(&hello.client_id);
            return;
        }
        self.nodes.insert(hello.client_id.clone());
    }
}
