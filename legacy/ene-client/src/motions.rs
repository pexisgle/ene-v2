//! The motion catalog every character shares: `assets/motions/motions.toml`.
//!
//! Which motions the AI may play, the file behind each name, whether it loops
//! or rests in place, which postures a perch offers and what plays in each
//! app state are data here, so adding or retuning a motion needs no code.

use anyhow::{Context as _, Result, ensure};
use ene_vrm_wgpu::Motion;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

/// The folder below the assets folder that holds the catalog and its clips.
pub(crate) const DIR: &str = "motions";
const MANIFEST: &str = "motions.toml";

/// The app states that play a motion of their own.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Idle,
    Drag,
    Listening,
    Thinking,
    Offline,
    HeadPat,
    Tap,
}

/// The installed motions, in the order the file lists them.
#[derive(Debug, Default)]
pub(crate) struct Catalog {
    roles: HashMap<Role, String>,
    motions: Vec<Named>,
}

#[derive(Debug)]
struct Named {
    name: String,
    motion: Motion,
    /// Whether a perch may sit in it.
    perch: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    roles: HashMap<Role, String>,
    #[serde(default)]
    motion: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    file: String,
    #[serde(default, rename = "loop")]
    looping: bool,
    #[serde(default)]
    resting: bool,
    #[serde(default)]
    perch: bool,
}

impl Catalog {
    /// Reads the catalog below `assets`. Without one no motion is offered.
    pub(crate) fn load(assets: &Path) -> Self {
        let dir = assets.join(DIR);
        let manifest = std::fs::read_to_string(dir.join(MANIFEST))
            .context("the file cannot be read")
            .and_then(|text| parse(&text));
        let manifest = manifest.unwrap_or_else(|error| {
            tracing::warn!("no motion can be played: {error:#}");
            Manifest::default()
        });
        let installed = manifest.motion.into_iter().filter_map(|entry| {
            let path = dir.join(entry.file);
            path.is_file().then_some(Named {
                name: entry.name,
                motion: Motion {
                    path,
                    looping: entry.looping,
                    resting: entry.resting,
                },
                perch: entry.perch,
            })
        });
        Self {
            roles: manifest.roles,
            motions: installed.collect(),
        }
    }

    /// The motion a name refers to, however the caller writes its case and
    /// hyphens.
    pub(crate) fn motion(&self, name: &str) -> Option<&Motion> {
        let name = name.trim().to_ascii_lowercase().replace('-', "_");
        let named = self.motions.iter().find(|named| named.name == name);
        named.map(|named| &named.motion)
    }

    /// What an app state plays.
    pub(crate) fn role(&self, role: Role) -> Option<&Motion> {
        self.motion(self.roles.get(&role)?)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.motions.iter().map(|named| named.name.as_str())
    }

    /// The names a perch may sit in.
    pub(crate) fn postures(&self) -> impl Iterator<Item = &str> {
        let postures = self.motions.iter().filter(|named| named.perch);
        postures.map(|named| named.name.as_str())
    }
}

fn parse(text: &str) -> Result<Manifest> {
    let manifest: Manifest = toml::from_str(text)?;
    let mut seen = HashSet::new();
    for entry in &manifest.motion {
        let name = entry.name.as_str();
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "motion names use a-z, 0-9 and '_'"
        );
        ensure!(seen.insert(name), "duplicate motion name {name}");
    }
    for (role, name) in &manifest.roles {
        ensure!(
            seen.contains(name.as_str()),
            "{role:?} plays {name}, which is not a motion"
        );
    }
    Ok(manifest)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::path::PathBuf;

    /// This repository's catalog.
    pub(crate) fn repository() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets")
    }

    /// An assets folder with the repository's catalog and empty clips for
    /// `files` only.
    pub(crate) fn installed(files: &[&str]) -> Result<tempfile::TempDir> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join(DIR);
        std::fs::create_dir(&dir)?;
        std::fs::copy(repository().join(DIR).join(MANIFEST), dir.join(MANIFEST))?;
        for file in files {
            std::fs::write(dir.join(file), [])?;
        }
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    #[test]
    fn the_shipped_catalog_names_an_installed_clip_for_every_motion_and_role() {
        let catalog = Catalog::load(&repository());
        let text =
            std::fs::read_to_string(repository().join(DIR).join(MANIFEST)).expect("the file");
        let listed = parse(&text).expect("a valid catalog").motion;
        assert!(
            catalog
                .names()
                .eq(listed.iter().map(|entry| entry.name.as_str()))
        );
        for role in [
            Role::Idle,
            Role::Drag,
            Role::Listening,
            Role::Thinking,
            Role::Offline,
            Role::HeadPat,
            Role::Tap,
        ] {
            assert!(catalog.role(role).is_some(), "{role:?}");
        }
        assert!(
            catalog
                .postures()
                .eq(["idle", "sit_idle", "sit_swing_legs"])
        );
    }

    #[test]
    fn looping_and_resting_come_from_the_catalog() {
        let catalog = Catalog::load(&repository());
        let flags = |name| {
            let motion = catalog.motion(name).expect(name);
            (motion.looping, motion.resting)
        };
        assert_eq!(flags("sit_idle"), (true, true));
        assert_eq!(flags("drag_held"), (true, false));
        assert_eq!(flags("sleepy_nod"), (false, true));
        assert_eq!(flags("wave"), (false, false));
    }

    #[test]
    fn a_name_is_found_however_it_is_written() {
        let catalog = Catalog::load(&repository());
        let sit = catalog.motion("sit_idle");
        assert!(sit.is_some());
        assert_eq!(catalog.motion(" SIT-IDLE "), sit);
        assert_eq!(catalog.motion("../motions/perch-idle"), None);
        assert_eq!(catalog.motion("missing"), None);
    }

    #[test]
    fn duplicate_names_and_unknown_roles_are_rejected() {
        let duplicate = "[[motion]]\nname = \"x\"\nfile = \"a.vrma\"\n\
                         [[motion]]\nname = \"x\"\nfile = \"b.vrma\"\n";
        assert!(parse(duplicate).is_err());
        assert!(parse("[roles]\nidle = \"missing\"\n").is_err());
        assert!(parse("[roles]\ndancing = \"x\"\n").is_err());
        assert!(parse("[[motion]]\nname = \"Wave\"\nfile = \"a.vrma\"\n").is_err());
    }
}
