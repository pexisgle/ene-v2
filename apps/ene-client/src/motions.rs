//! The motion catalog every character shares: `assets/motions/motions.toml`.
//!
//! Which motions the AI may play, the file behind each name, whether it loops
//! or rests in place, which postures a perch offers and what plays in each
//! app state are data here, so adding or retuning a motion needs no code.

use crate::overlay::renderer::normalize_path;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

/// The folder below the assets folder that holds the catalog and its clips.
pub(crate) const DIR: &str = "motions";
const MANIFEST: &str = "motions.toml";

/// A motion resolved to a file the renderer can load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Clip {
    pub(crate) path: String,
    pub(crate) looping: bool,
    /// The character stays at rest rather than gesturing.
    pub(crate) resting: bool,
}

/// The app states that play a motion of their own.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Role {
    Idle,
    Drag,
    Listening,
    Thinking,
    Offline,
    HeadPat,
    Tap,
}

#[derive(Debug, Default)]
pub(crate) struct Catalog {
    dir: PathBuf,
    roles: Roles,
    motions: Vec<Entry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    roles: Roles,
    #[serde(default)]
    motion: Vec<Entry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Roles {
    idle: Option<String>,
    drag: Option<String>,
    listening: Option<String>,
    thinking: Option<String>,
    offline: Option<String>,
    head_pat: Option<String>,
    tap: Option<String>,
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
    #[serde(default)]
    aliases: Vec<String>,
}

impl Catalog {
    /// Reads the catalog below `assets`. Without one no motion is offered.
    pub(crate) fn load(assets: &Path) -> Self {
        let dir = assets.join(DIR);
        let text = match std::fs::read_to_string(dir.join(MANIFEST)) {
            Ok(text) => text,
            Err(error) => {
                tracing::debug!(%error, "no motion catalog");
                return Self {
                    dir,
                    ..Self::default()
                };
            }
        };
        Self::parse(dir.clone(), &text).unwrap_or_else(|error| {
            tracing::warn!(%error, "the motion catalog is invalid");
            Self {
                dir,
                ..Self::default()
            }
        })
    }

    fn parse(dir: PathBuf, text: &str) -> Result<Self> {
        let manifest: Manifest = toml::from_str(&text.replace("\r\n", "\n"))?;
        let mut seen = HashSet::new();
        for entry in &manifest.motion {
            for name in std::iter::once(&entry.name).chain(&entry.aliases) {
                ensure!(
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                    "motion names use a-z, 0-9 and '_'"
                );
                ensure!(seen.insert(name.as_str()), "duplicate motion name {name}");
            }
            ensure!(
                relative_vrma(&entry.file),
                "motion {} must name a .vrma file inside the motions folder",
                entry.name
            );
        }
        Ok(Self {
            dir,
            roles: manifest.roles,
            motions: manifest.motion,
        })
    }

    /// Looks a motion up by name, alias or, as earlier versions did, by the
    /// stem of its file.
    fn entry(&self, name: &str) -> Option<&Entry> {
        let key = normalize(name);
        self.motions
            .iter()
            .find(|entry| entry.name == key || entry.aliases.contains(&key))
            .or_else(|| {
                self.motions.iter().find(|entry| {
                    Path::new(&entry.file)
                        .file_stem()
                        .is_some_and(|stem| normalize(&stem.to_string_lossy()) == key)
                })
            })
    }

    /// The installed clip a motion name refers to.
    pub(crate) fn clip(&self, name: &str) -> Option<Clip> {
        self.entry(name).and_then(|entry| self.resolve(entry))
    }

    fn resolve(&self, entry: &Entry) -> Option<Clip> {
        Some(Clip {
            path: normalize_path(&self.dir.join(&entry.file))?,
            looping: entry.looping,
            resting: entry.resting,
        })
    }

    /// The installed motions, in catalog order.
    pub(crate) fn names(&self) -> Vec<String> {
        self.installed(|_| true)
    }

    /// The installed postures a perch may sit in, in catalog order.
    pub(crate) fn postures(&self) -> Vec<String> {
        self.installed(|entry| entry.perch)
    }

    /// Whether `name` is a posture a perch may sit in.
    pub(crate) fn is_posture(&self, name: &str) -> bool {
        self.motions
            .iter()
            .any(|entry| entry.perch && entry.name == name)
    }

    fn installed(&self, filter: impl Fn(&Entry) -> bool) -> Vec<String> {
        self.motions
            .iter()
            .filter(|entry| filter(entry) && self.resolve(entry).is_some())
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// The clip an app state plays, if the catalog names an installed one.
    pub(crate) fn role(&self, role: Role) -> Option<Clip> {
        let roles = &self.roles;
        let name = match role {
            Role::Idle => &roles.idle,
            Role::Drag => &roles.drag,
            Role::Listening => &roles.listening,
            Role::Thinking => &roles.thinking,
            Role::Offline => &roles.offline,
            Role::HeadPat => &roles.head_pat,
            Role::Tap => &roles.tap,
        };
        self.clip(name.as_deref()?)
    }
}

fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

/// Whether `file` is a `.vrma` below the motions folder on every platform.
fn relative_vrma(file: &str) -> bool {
    !file.contains(':')
        && file
            .split(['/', '\\'])
            .all(|segment| !matches!(segment, "" | "." | ".."))
        && file.rsplit_once('.').is_some_and(|(stem, extension)| {
            !stem.is_empty() && extension.eq_ignore_ascii_case("vrma")
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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

    #[test]
    fn the_shipped_catalog_names_an_installed_clip_for_every_motion_and_role() {
        let catalog = Catalog::load(&repository());
        let names = catalog.names();
        assert_eq!(names.len(), catalog.motions.len());
        assert!(names.contains(&"wave".to_owned()));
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
        assert_eq!(catalog.postures(), ["idle", "sit_idle", "sit_swing_legs"]);
    }

    #[test]
    fn looping_and_resting_come_from_the_catalog() {
        let catalog = Catalog::load(&repository());
        let flags = |name| {
            let clip = catalog.clip(name).expect(name);
            (clip.looping, clip.resting)
        };
        assert_eq!(flags("sit_idle"), (true, true));
        assert_eq!(flags("drag_held"), (true, false));
        assert_eq!(flags("sleepy_nod"), (false, true));
        assert_eq!(flags("wave"), (false, false));
    }

    #[test]
    fn names_aliases_and_file_stems_resolve_to_the_same_clip() {
        let catalog = Catalog::load(&repository());
        let sit = catalog.clip("sit_idle");
        assert!(sit.is_some());
        for name in ["sit", "SIT-IDLE", "perch-idle", "perch_idle"] {
            assert_eq!(catalog.clip(name), sit, "{name}");
        }
        assert_eq!(catalog.clip("../motions/perch-idle"), None);
        assert_eq!(catalog.clip("missing"), None);
    }

    #[test]
    fn unsafe_files_and_duplicate_names_are_rejected() {
        let parse = |body: &str| Catalog::parse(PathBuf::new(), body);
        for file in ["../x.vrma", "/x.vrma", "C:/x.vrma", "x.vrm", ".vrma"] {
            let text = format!("[[motion]]\nname = \"x\"\nfile = \"{file}\"\n");
            assert!(parse(&text).is_err(), "{file}");
        }
        let duplicate = "[[motion]]\nname = \"x\"\nfile = \"a.vrma\"\n\
                         [[motion]]\nname = \"y\"\nfile = \"b.vrma\"\naliases = [\"x\"]\n";
        assert!(parse(duplicate).is_err());
        assert!(parse("[[motion]]\nname = \"Wave\"\nfile = \"a.vrma\"\n").is_err());
    }
}
