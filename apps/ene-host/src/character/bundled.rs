//! Characters shipped under `assets/characters/<folder>/character.toml`.

use ene_core::bundled_character::{BundledCharacter, MANIFEST};
use ene_rpc as w;
use std::path::Path;

/// A bundled character ready to seed a state.
#[derive(Clone, Debug)]
pub(crate) struct Seed {
    pub(crate) character: w::Character,
    pub(crate) companion: Option<w::Companion>,
}

impl Seed {
    /// The records that remember this seed's deletion, as `<kind>:<id>`, so a
    /// start after the person deleted one leaves it out.
    pub(crate) fn dismissals(&self) -> Vec<String> {
        let mut dismissed = vec![crate::configuration::dismissal(
            "character",
            &self.character.id,
        )];
        if let Some(companion) = &self.companion {
            dismissed.push(crate::configuration::dismissal("companion", &companion.id));
        }
        dismissed
    }
}

/// Reads every `characters/*/character.toml` below `assets`, in folder order.
/// A definition that cannot be read is skipped with a warning, so one broken
/// folder does not keep the others from being offered.
pub(crate) fn load(assets: &Path) -> Vec<Seed> {
    let Ok(entries) = std::fs::read_dir(assets.join("characters")) else {
        return Vec::new();
    };
    let mut folders: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    folders.sort_unstable();
    folders
        .into_iter()
        .filter_map(|folder| {
            let path = assets.join("characters").join(&folder).join(MANIFEST);
            let parsed = std::fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|text| BundledCharacter::parse(&text));
            match parsed {
                Ok(bundled) => Some(seed(&assets.join("characters").join(&folder), bundled)),
                Err(error) => {
                    tracing::warn!(%folder, %error, "skipping a bundled character");
                    None
                }
            }
        })
        .collect()
}

fn seed(folder: &Path, bundled: BundledCharacter) -> Seed {
    let BundledCharacter {
        id,
        avatar,
        companion,
        profile,
    } = bundled;
    let (name, profile) = crate::character::profile(profile);
    let character = w::Character {
        id: id.clone(),
        name,
        profile: Some(profile).into(),
        // The host stores this file under its ID when it starts.
        avatar: folder.join(avatar).to_string_lossy().into_owned(),
        ..Default::default()
    };
    // The companion starts as a copy; a later start only fills what it lacks.
    let companion = companion.map(|companion| w::Companion {
        id,
        name: companion.name,
        profile: character.profile.clone(),
        avatar: character.avatar.clone(),
        ..Default::default()
    });
    Seed {
        character,
        companion,
    }
}

/// The assets folder the host reads bundled characters from: the explicit
/// setting, else the first folder with a `characters` directory among the
/// installed locations and, in a debug build, this repository's `assets`.
pub(crate) fn assets_dir(explicit: Option<&Path>) -> Option<std::path::PathBuf> {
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

/// This repository's assets, for tests that start a host.
#[cfg(test)]
pub(crate) fn repository() -> Vec<Seed> {
    load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_ships_the_default_character() {
        let seeds = repository();
        let ene = seeds
            .iter()
            .find(|seed| seed.character.id == "ene")
            .expect("assets/characters/ene");
        assert!(std::path::Path::new(&ene.character.avatar).ends_with("characters/ene/ENE.vrm"));
        assert_eq!(ene.character.name.as_str(), "エネ");
        let companion = ene.companion.as_ref().expect("default companion");
        assert_eq!(
            (companion.id.as_str(), companion.name.as_str()),
            ("ene", "エネ")
        );
    }

    #[test]
    fn a_broken_definition_is_skipped_without_hiding_the_others() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for (folder, text) in [
            (
                "a",
                "id = \"a\"\navatar = \"../x.vrm\"\n[profile]\nname=\"A\"\npersona=\"\"\nspeech=\"\"\n",
            ),
            (
                "b",
                "id = \"b\"\navatar = \"b.vrm\"\n[profile]\nname=\"B\"\npersona=\"\"\nspeech=\"\"\n",
            ),
        ] {
            let folder = dir.path().join("characters").join(folder);
            std::fs::create_dir_all(&folder)?;
            std::fs::write(folder.join(MANIFEST), text)?;
        }
        let seeds = load(dir.path());
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            std::path::PathBuf::from(&seeds[0].character.avatar),
            dir.path().join("characters/b/b.vrm")
        );
        assert!(seeds[0].companion.is_none());
        Ok(())
    }
}
