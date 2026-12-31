//! The presences: what a connected client declares, and moving a companion
//! between the devices that hold it.

use super::Kernel;
use crate::{
    clock::now_iso8601,
    error::{KernelError, KernelResult},
    resident::Order,
    state::ClientHello,
};
use ene_domain::id::{ClientId, CompanionId};

impl Kernel {
    /// Registers what a client declares and answers the companions it received.
    pub async fn connect_client(&self, hello: ClientHello) -> KernelResult<Vec<CompanionId>> {
        let client_id = hello.client_id.clone();
        self.inner.with_state(|state| state.set_client(&hello));
        let placed: Vec<CompanionId> = self.inner.with_state(|state| {
            let known: Vec<CompanionId> = self.companions();
            known
                .into_iter()
                .filter(|id| state.place_companion_if_unheld(&client_id, id))
                .collect()
        });
        for companion_id in &placed {
            self.persist_presence(companion_id, Some(&client_id), false)
                .await;
            self.send_order(companion_id, Order::Inbox);
        }
        Ok(self
            .inner
            .with_state(|state| state.companions_on(&client_id)))
    }

    /// Replaces what a connected client declares, without moving a companion.
    pub async fn update_client(&self, hello: ClientHello) -> KernelResult<()> {
        if self
            .inner
            .with_state(|state| state.roles_of(&hello.client_id))
            .is_empty()
        {
            return Err(KernelError::not_found(format!(
                "{} is not connected",
                hello.client_id
            )));
        }
        self.inner.with_state(|state| state.set_client(&hello));
        Ok(())
    }

    /// Forgets a client and frees the companions that were on it.
    pub async fn disconnect_client(&self, client_id: &ClientId) -> KernelResult<()> {
        let vacated: Vec<CompanionId> = self.inner.with_state(|state| {
            let known = self.companions();
            let freed = known
                .into_iter()
                .filter(|id| state.vacate_companion(client_id, id))
                .collect();
            state.disconnect_client(client_id);
            freed
        });
        for companion_id in &vacated {
            self.persist_presence(companion_id, None, false).await;
        }
        Ok(())
    }

    /// Moves a companion to the presence the person just called it to, and
    /// answers the new presence generation. A reply in flight keeps running.
    pub async fn call_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.inner.loops.lock().contains_key(companion_id) {
            return Err(KernelError::not_found(format!("companion {companion_id}")));
        }
        let epoch = self
            .inner
            .with_state(|state| state.call_companion(client_id, companion_id))?;
        self.persist_presence(companion_id, Some(client_id), false)
            .await;
        self.send_order(companion_id, Order::Inbox);
        Ok(epoch)
    }

    /// Puts a companion to rest until it is called again.
    pub async fn dismiss_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.inner.loops.lock().contains_key(companion_id) {
            return Err(KernelError::not_found(format!("companion {companion_id}")));
        }
        let epoch = self
            .inner
            .with_state(|state| state.dismiss_companion(client_id, companion_id))?;
        self.persist_presence(companion_id, None, true).await;
        Ok(epoch)
    }

    async fn persist_presence(
        &self,
        companion_id: &CompanionId,
        client_id: Option<&ClientId>,
        dismissed: bool,
    ) {
        if let Err(error) = self
            .inner
            .store
            .set_companion_presence(companion_id, client_id, dismissed, &now_iso8601())
            .await
        {
            tracing::warn!(%error, companion = %companion_id, "the companion presence was not saved");
        }
    }
}
