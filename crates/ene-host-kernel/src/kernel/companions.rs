//! The companions the kernel holds: giving the bundled characters a companion,
//! listing, creating, re-profiling and deleting them, and keeping the blobs
//! their stored dialogue still names alive.

use super::{
    Kernel, KernelInner,
    history::{erase_outcome, plugins_left, resume_loops},
};
use crate::{
    dialogue::compact,
    error::{KernelError, KernelResult},
    resident::{self, clock::now_iso8601},
};
use ene_domain::{
    character::BundledCharacter,
    id::{BlobId, CompanionId, PluginId},
    safety::Stimulus,
};
use ene_plugin_abi::model::{Message, blob_reference_id};
use ene_store::companions::{NewCompanion, StoredCompanion};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl Kernel {
    /// Gives every bundled character a companion, leaving the ones already
    /// here untouched so a person's history is never reset by an update.
    pub async fn bootstrap_bundled_characters(
        &self,
        characters: Vec<BundledCharacter>,
    ) -> KernelResult<Vec<CompanionId>> {
        let mut created = Vec::new();
        for character in characters {
            if self
                .inner
                .store
                .get_companion(&character.id)
                .await?
                .is_some()
            {
                continue;
            }
            let new = NewCompanion {
                id: character.id.clone(),
                avatar_sha256: None,
                profile: character.profile,
            };
            self.inner
                .store
                .put_companion(0, &new, &now_iso8601())
                .await?;
            let companion_id = character.id;
            self.inner
                .with_state(|state| state.set_residency(companion_id.clone(), None, 0, false));
            resident::spawn(&self.inner, companion_id.clone());
            created.push(companion_id);
        }
        Ok(created)
    }

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> KernelResult<Vec<StoredCompanion>> {
        Ok(self.inner.store.list_companions().await?)
    }

    /// Creates or re-profiles a companion and answers its new revision.
    pub async fn put_companion(
        &self,
        companion: NewCompanion,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let companion_id = companion.id.clone();
        let revision = self
            .inner
            .store
            .put_companion(expected_revision, &companion, &now_iso8601())
            .await?;
        if expected_revision == 0 {
            self.inner
                .with_state(|state| state.set_residency(companion_id.clone(), None, 0, false));
            resident::spawn(&self.inner, companion_id);
        }
        Ok(revision)
    }

    /// Recomputes kept blobs across every companion (called on startup after
    /// reopening a persistent blob store).
    pub async fn refresh_all_blobs(&self) {
        for companion_id in self.companions() {
            refresh_blobs(&self.inner, &companion_id).await;
        }
    }

    /// Deletes a companion, its timeline and what only it remembered. A companion
    /// answering right now is refused: the reply it is writing belongs to the
    /// timeline this would remove.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
    ) -> KernelResult<()> {
        let accepting = self.inner.accepting.lock().await;
        if self
            .inner
            .with_state(|state| state.has_active_turn(companion_id))
        {
            return Err(KernelError::conflict(format!(
                "{companion_id} is answering; stop the reply first"
            )));
        }
        let scope = if delete_shared_messages {
            None
        } else {
            Some(companion_id)
        };
        let paused = self.pause_loops(scope).await;
        let unfinished = self
            .delete_companion_rows(companion_id, delete_shared_messages)
            .await;
        resume_loops(paused);
        drop(accepting);
        erase_outcome(
            &format!("{companion_id} is gone"),
            &plugins_left(&unfinished?),
        )
    }

    /// Deletes the companion's rows and tells the plugins, answering what did
    /// not confirm.
    async fn delete_companion_rows(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
    ) -> KernelResult<Vec<PluginId>> {
        self.inner.bump_erase_generation();
        self.inner
            .store
            .delete_companion(companion_id, delete_shared_messages, &now_iso8601())
            .await?;
        // What a plugin was handed of this timeline, and the prefix it last gave
        // it, describe a companion that is gone.
        compact::forget_cursors(&self.inner.store, Some(companion_id), None).await;
        self.inner
            .plugins
            .forget_companion_prefixes(Some(companion_id));
        refresh_blobs(&self.inner, companion_id).await;
        self.inner
            .with_state(|state| state.delete_companion(companion_id));
        // The sender goes too, and its loop ends with the channel.
        self.inner.loops.lock().remove(companion_id);
        Ok(self
            .inner
            .plugins
            .run_on_companion_deleted(companion_id, &CancellationToken::new())
            .await)
    }
}

/// Recomputes the blobs kept alive for one companion from what is stored: the
/// images its turns since the summary replay and the ones its inbox carries. An
/// error keeps the previous set, so a store that cannot be read never costs the
/// person an image they already sent.
pub(crate) async fn refresh_blobs(inner: &Arc<KernelInner>, companion_id: &CompanionId) {
    let Some(blobs) = inner.blobs.as_ref() else {
        return;
    };
    let _keeping = inner.keeping.lock().await;
    let kept = match blobs_to_keep(inner, companion_id).await {
        Ok(kept) => kept,
        Err(error) => {
            tracing::warn!(%error, companion = %companion_id, "the blobs to keep were not recomputed");
            return;
        }
    };
    if let Err(error) = blobs.keep_for(companion_id, kept).await {
        tracing::warn!(%error, companion = %companion_id, "the blobs to keep were not updated");
    }
}

/// Every blob one companion's stored dialogue still names.
async fn blobs_to_keep(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> KernelResult<BTreeSet<BlobId>> {
    let covered = inner
        .store
        .get_summary(companion_id)
        .await?
        .map(|summary| summary.up_to_message_seq);
    let turns = inner
        .store
        .list_turns_with_steps(companion_id, covered)
        .await?;
    let mut kept = BTreeSet::new();
    // A failed turn is never replayed, so it keeps nothing.
    for (_, steps) in turns.iter().filter(|(turn, _)| turn.state != "failed") {
        for step in steps {
            keep_step_references(&step.parts_json, &mut kept);
        }
    }
    for row in inner.store.list_inbox(companion_id).await? {
        // A row that cannot be read is dropped by the loop, so it keeps nothing.
        if let Ok(stimulus) = serde_json::from_str::<Stimulus>(&row.payload_json) {
            kept.extend(stimulus.blob_ids);
        }
    }
    Ok(kept)
}

/// Adds the blobs one recorded step's message names.
fn keep_step_references(parts_json: &str, kept: &mut BTreeSet<BlobId>) {
    let Ok(Message::User { content }) = serde_json::from_str::<Message>(parts_json) else {
        return;
    };
    kept.extend(content.iter().filter_map(blob_reference_id));
}
