//! Companions: what one holds, and saving, deleting and passing one on.

use crate::{
    actor::{Actor, id},
    error::{Reason, reject},
    store,
};
use anyhow::Result;
use ene_rpc as w;

pub(crate) mod avatars;
pub(crate) mod bundled;
pub(crate) mod package;
pub(crate) mod reactions;

impl Actor {
    /// Saves a companion whole. A write based on an older revision is
    /// refused, so two editors never silently undo each other.
    pub(crate) async fn put_companion(&mut self, mut value: w::Companion) -> Result<w::Companion> {
        if value.id.is_empty() {
            value.id = id();
        }
        crate::configuration::identifier(&value.id)?;
        validate(&value)?;
        let mut db = self.db.acquire().await?;
        let saved = store::get::<w::Companion>(&mut db, &value.id).await?;
        let saved = saved.map_or_default(|saved| saved.models);
        crate::configuration::check_assigned(&self.host.models, &mut db, &saved, &value.models)
            .await?;
        drop(db);
        store::save_setting(&self.db, &mut value).await?;
        self.announce_snapshot().await?;
        Ok(value)
    }

    /// Deletes a companion: refused while it is talking or working, then its
    /// record and everything it alone owns, and what it was doing.
    pub(crate) async fn delete_companion(&mut self, request: w::Id) -> Result<w::Empty> {
        if self.conversations.turns.contains_key(&request.id) {
            return Err(reject(Reason::CompanionTalking));
        }
        let mut db = self.db.acquire().await?;
        let working = crate::work::busy(&mut db, &request.id).await?;
        drop(db);
        if working {
            return Err(reject(Reason::CompanionWorking));
        }
        let mut tx = self.db.begin().await?;
        store::delete::<w::Companion>(&mut tx, &request.id).await?;
        crate::journal::forget(&mut tx, Some(&request.id)).await?;
        crate::memory::forget(&mut tx, Some(&request.id)).await?;
        crate::skills::forget(&mut tx, Some(&request.id)).await?;
        crate::work::forget(&mut tx, Some(&request.id)).await?;
        crate::inbox::forget(&mut tx, Some(&request.id)).await?;
        crate::schedule::forget(&mut tx, Some(&request.id)).await?;
        crate::device::perception::forget(&mut tx, Some(&request.id)).await?;
        store::delete::<w::Activation>(&mut tx, &request.id).await?;
        tx.commit().await?;
        crate::voice::stop_speech(self, &request.id);
        self.activations.remove(request.id.as_str());
        self.conversations.forget(&request.id);
        self.announce_snapshot().await?;
        Ok(w::Empty::default())
    }
}

fn validate(value: &w::Companion) -> Result<()> {
    if value.name.trim().is_empty() {
        return Err(reject(Reason::NameRequired));
    }
    if serde_json::to_vec(&value.profile)?.len() > 16_000 {
        return Err(reject(Reason::ProfileTooLarge));
    }
    // A companion says how it talks, works and sounds, and nothing else of what
    // a model does is its own to decide.
    let mut roles = value
        .models
        .iter()
        .filter_map(|model| model.role.as_known());
    let unpersonal = roles.any(|role| !role.personal());
    if !(value.avatar.is_empty() || avatars::is_id(&value.avatar))
        || value.voices.len() > 32
        || !value.voices.iter().all(valid_voice)
        || unpersonal
    {
        return Err(reject(Reason::InvalidCompanion));
    }
    Ok(())
}

/// A voice names its model and speaker briefly, and its settings are the small
/// texts an engine takes. A voice may have travelled here from another host, so
/// what it carries is not checked against any engine's table: the engine that
/// speaks reads only what it declares, inside its own range.
fn valid_voice(voice: &w::Voice) -> bool {
    let held: usize = voice
        .settings
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .sum();
    voice.model.len() <= 256 && voice.voice.len() <= 256 && held <= crate::settings::BUDGET
}

/// Who the companion is to a model.
pub(crate) fn persona(companion: &w::Companion) -> ene_core::persona::Persona {
    let profile = (*companion.profile).clone();
    ene_core::persona::Persona {
        name: companion.name.clone(),
        persona: profile.persona,
        speech: profile.speech,
        facets: profile.facets,
        examples: profile.examples,
        background: profile.background,
        expressions: profile.expressions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestActor;

    #[tokio::test]
    async fn a_stale_write_is_refused() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let companion = actor.companion("ene").await?;
        let mut renamed = companion.clone();
        renamed.name = "新しい名前".into();
        actor.put_companion(renamed).await?;
        let mut stale = companion;
        stale.name = "古い名前".into();
        assert!(actor.put_companion(stale).await.is_err());
        assert_eq!(actor.companion("ene").await?.name, "新しい名前");
        Ok(())
    }
}
