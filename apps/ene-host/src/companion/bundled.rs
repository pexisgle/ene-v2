//! The companions a new state starts with, shipped as files under
//! `assets/characters/<folder>/character.toml`.

use super::avatars::Avatars;
use crate::store;
use anyhow::Result;
use ene_core::bundled_character::{BundledCharacter, MANIFEST};
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// A bundled definition, and the folder its files are in.
#[derive(Clone, Debug)]
pub(crate) struct Bundled {
    folder: PathBuf,
    definition: BundledCharacter,
}

impl Bundled {
    /// The companion it becomes, whose model is stored.
    async fn companion(self, avatars: &Avatars) -> Result<w::Companion> {
        let BundledCharacter {
            id,
            avatar,
            profile,
        } = self.definition;
        let model = tokio::fs::read(self.folder.join(avatar)).await?;
        Ok(w::Companion {
            id,
            name: profile.name,
            profile: Some(w::Profile {
                persona: profile.persona,
                speech: profile.speech,
                facets: profile.facets,
                examples: profile.examples,
                background: profile.background,
                expressions: profile.expressions,
                ..Default::default()
            })
            .into(),
            avatar: avatars.store(model).await?,
            ..Default::default()
        })
    }
}

/// The mark that a companion was made of a bundled character. From then on it is
/// the person's, to change and to delete.
#[derive(Serialize, Deserialize)]
struct Offered {}

impl store::Record for Offered {
    const KIND: &'static str = "bundled";
}

/// Reads every `characters/*/character.toml` below `assets`, in folder order.
/// A definition that cannot be read is skipped with a warning, so one broken
/// folder does not keep the others from being offered.
pub(crate) fn load(assets: &Path) -> Vec<Bundled> {
    let Ok(entries) = std::fs::read_dir(assets.join("characters")) else {
        return Vec::new();
    };
    let mut folders: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    folders.sort_unstable();
    folders
        .into_iter()
        .filter_map(|folder| {
            let definition = std::fs::read_to_string(folder.join(MANIFEST))
                .map_err(anyhow::Error::from)
                .and_then(|text| BundledCharacter::parse(&text));
            match definition {
                Ok(definition) => Some(Bundled { folder, definition }),
                Err(error) => {
                    tracing::warn!(folder = %folder.display(), %error, "skipping a bundled character");
                    None
                }
            }
        })
        .collect()
}

/// Makes a companion of every bundled character this state was not offered yet,
/// then drops the models nobody wears. One that cannot be made is skipped with a
/// warning, and tried again at the next start.
pub(crate) async fn offer(db: &SqlitePool, avatars: &Avatars, bundled: Vec<Bundled>) -> Result<()> {
    let mut tx = db.begin().await?;
    for bundled in bundled {
        let id = bundled.definition.id.clone();
        if store::get::<Offered>(&mut tx, &id).await?.is_some() {
            continue;
        }
        match bundled.companion(avatars).await {
            Ok(mut companion) => {
                store::put_setting(&mut tx, &mut companion).await?;
                store::put(&mut tx, &id, &Offered {}).await?;
            }
            Err(error) => tracing::warn!(%id, %error, "skipping a bundled character"),
        }
    }
    let companions = store::list::<w::Companion>(&mut tx).await?.into_iter();
    let worn = companions.map(|companion| companion.avatar).collect();
    tx.commit().await?;
    avatars.keep_only(&worn)
}

/// The assets folder the host reads bundled characters from: the explicit
/// setting, else the first folder with a `characters` directory among the
/// installed locations and, in a debug build, this repository's `assets`.
pub(crate) fn assets_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_owned());
    }
    let exe = std::env::current_exe().ok();
    let sibling = exe.as_deref().and_then(Path::parent);
    let mut candidates = Vec::new();
    if let Some(sibling) = sibling {
        candidates.push(sibling.join("assets"));
        candidates.push(sibling.join("../share/ene/assets"));
    }
    candidates.extend([
        "/usr/local/share/ene/assets".into(),
        "/usr/share/ene/assets".into(),
        "assets".into(),
    ]);
    if cfg!(debug_assertions) {
        candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets"));
    }
    candidates
        .into_iter()
        .find(|path| path.join("characters").is_dir())
}

/// This repository's characters, for tests that start a host.
#[cfg(test)]
pub(crate) fn repository() -> Vec<Bundled> {
    load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        actor::{Actor, Setup},
        companion::avatars,
        testing::folder,
    };

    /// Ships a character in the folder `id`.
    fn ship(assets: &Path, id: &str, avatar: &str, persona: &str) -> Result<()> {
        let folder = assets.join("characters").join(id);
        std::fs::create_dir_all(&folder)?;
        let model = avatars::vrm(&serde_json::json!({"name": persona}));
        std::fs::write(folder.join("model.vrm"), model)?;
        let definition = format!(
            "id = '{id}'\navatar = '{avatar}'\n\
             [profile]\nname = '{id}'\npersona = '{persona}'\nspeech = ''\n"
        );
        Ok(std::fs::write(folder.join(MANIFEST), definition)?)
    }

    /// The companions of a host on `state` that comes with `assets`.
    async fn started(state: &Path, assets: &Path) -> Result<(Actor, Vec<w::Companion>)> {
        let setup = Setup {
            characters: load(assets),
            ..Setup::on(state)?
        };
        let actor = Actor::open(setup).await?.0;
        let companions = store::list(&mut *actor.db.acquire().await?).await?;
        Ok((actor, companions))
    }

    #[test]
    fn the_repository_ships_the_default_character() {
        let ene = repository()
            .into_iter()
            .find(|bundled| bundled.definition.id == "ene")
            .expect("assets/characters/ene");
        assert!(ene.folder.join(&ene.definition.avatar).is_file());
    }

    /// Neither a definition nor a model that is broken hides the others, and what
    /// was fixed comes with the next start.
    #[tokio::test]
    async fn a_broken_character_is_skipped_until_it_is_fixed() -> Result<()> {
        let (state, assets) = (folder()?, tempfile::tempdir()?);
        ship(assets.path(), "a", "../x.vrm", "definition")?;
        ship(assets.path(), "b", "missing.vrm", "model")?;
        ship(assets.path(), "c", "model.vrm", "whole")?;
        let (actor, companions) = started(state.path(), assets.path()).await?;
        let ids = |companions: Vec<w::Companion>| companions.into_iter().map(|c| c.id);
        assert!(ids(companions).eq(["c"]));
        actor.db.close().await;
        ship(assets.path(), "b", "model.vrm", "model")?;
        let (_, companions) = started(state.path(), assets.path()).await?;
        assert!(ids(companions).eq(["b", "c"]));
        Ok(())
    }

    /// From the first start on, the companion is the person's: a new release
    /// neither changes it nor brings back what was deleted.
    #[tokio::test]
    async fn a_companion_is_made_once_and_then_left_alone() -> Result<()> {
        let (state, assets) = (folder()?, tempfile::tempdir()?);
        ship(assets.path(), "ene", "model.vrm", "明るい")?;
        let (actor, companions) = started(state.path(), assets.path()).await?;
        let [ene] = &companions[..] else {
            anyhow::bail!("one companion");
        };
        assert_eq!(ene.profile.persona, "明るい");
        assert!(actor.host.avatars.read(&ene.avatar).await.is_ok());
        actor.db.close().await;

        ship(assets.path(), "ene", "model.vrm", "新しい人格")?;
        let (mut actor, kept) = started(state.path(), assets.path()).await?;
        assert_eq!(kept, companions);
        assert!(actor.host.avatars.read(&ene.avatar).await.is_ok());
        let id = w::Id {
            id: "ene".into(),
            ..Default::default()
        };
        actor.delete_companion(id).await?;
        actor.db.close().await;

        let (actor, left) = started(state.path(), assets.path()).await?;
        assert_eq!(left, []);
        assert!(actor.host.avatars.read(&ene.avatar).await.is_err());
        Ok(())
    }
}
