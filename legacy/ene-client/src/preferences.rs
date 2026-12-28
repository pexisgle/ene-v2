//! What this desktop remembers between launches: one file, which every part of
//! it may watch or change.

use anyhow::{Context as _, Result};
use ene_vrm_wgpu::Place;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::watch;

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    /// Who this device is at its host.
    pub id: String,
    /// Whether the window in front may be reported to the host.
    pub eyes: bool,
    /// Whether the companions here are read aloud.
    pub speaker: bool,
    pub stop_host_on_exit: bool,
    /// Whether the person turned a plugin on or off, by its id. The others
    /// follow their manifest.
    pub desktop_plugins: BTreeMap<String, bool>,
    /// The folder the companions may work in.
    pub workspace: Option<PathBuf>,
    /// How the companions are shown here. The others are shown as they come.
    pub avatars: BTreeMap<String, Avatar>,
    pub detection: crate::sound::Detection,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            id: crate::network::id(),
            eyes: false,
            speaker: true,
            stop_host_on_exit: true,
            desktop_plugins: BTreeMap::new(),
            workspace: None,
            avatars: BTreeMap::new(),
            detection: crate::sound::Detection::default(),
        }
    }
}

impl Preferences {
    pub(crate) fn avatar(&self, companion: &str) -> Avatar {
        self.avatars.get(companion).cloned().unwrap_or_default()
    }
}

/// How a companion is shown on this device. It belongs to the screen, not to the
/// companion, so it never reaches the host.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Avatar {
    /// How large it is drawn, in percent.
    pub size: f32,
    /// Where it was put last.
    pub place: Place,
}

impl Default for Avatar {
    fn default() -> Self {
        Self {
            size: 100.,
            place: Place::default(),
        }
    }
}

impl Avatar {
    /// The sizes a person can choose from.
    pub(crate) const SIZES: [f32; 7] = [50., 75., 100., 125., 150., 175., 200.];
}

/// The preferences and the file they are kept in.
#[derive(Clone)]
pub(crate) struct PreferenceFile {
    path: Arc<Path>,
    value: watch::Sender<Preferences>,
}

impl PreferenceFile {
    /// Reads the file, creating it on the first launch.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let value = match std::fs::read(path) {
            Ok(bytes) => parse(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let first = Preferences::default();
                // Another launch may have created the file while this one was
                // starting, in which case its device id wins.
                if create_json(path, &first)? {
                    first
                } else {
                    parse(&std::fs::read(path)?)?
                }
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path: path.into(),
            value: watch::Sender::new(value),
        })
    }

    pub(crate) fn get(&self) -> watch::Ref<'_, Preferences> {
        self.value.borrow()
    }

    pub(crate) fn watch(&self) -> watch::Receiver<Preferences> {
        self.value.subscribe()
    }

    /// Makes a change, which everybody sees once it is saved.
    pub(crate) fn change(&self, edit: impl FnOnce(&mut Preferences)) -> Result<()> {
        let mut saved = Ok(());
        self.value.send_if_modified(|value| {
            let mut next = value.clone();
            edit(&mut next);
            if next == *value {
                return false;
            }
            saved = replace_json(&self.path, &next);
            if saved.is_ok() {
                *value = next;
            }
            saved.is_ok()
        });
        saved
    }

    /// A file or folder this desktop keeps next to its preferences.
    pub(crate) fn beside(&self, name: &str) -> PathBuf {
        self.path.with_file_name(name)
    }
}

fn parse(bytes: &[u8]) -> Result<Preferences> {
    serde_json::from_slice(bytes).context("invalid desktop settings")
}

/// Stages JSON beside `path`, so the rename that publishes it never crosses a
/// filesystem.
fn stage(path: &Path, value: &impl serde::Serialize) -> Result<tempfile::NamedTempFile> {
    let folder = path.parent().context("the file has no folder")?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Writes `value` to `path`, in place of whatever was there.
pub(crate) fn replace_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    stage(path, value)?.persist(path)?;
    Ok(())
}

/// Creates `path` with `value`, reporting `false` when it already existed.
fn create_json(path: &Path, value: &impl serde::Serialize) -> Result<bool> {
    match stage(path, value)?.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::{Detection, Pause, Sensitivity};

    #[test]
    fn a_file_is_created_whole_or_not_at_all_and_never_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("character.json");
        let invalid = BTreeMap::from([((1, 2), 3)]);
        assert!(create_json(&path, &invalid).is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        assert!(create_json(&path, &"first")?);
        assert!(!create_json(&path, &"second")?);
        assert_eq!(std::fs::read_to_string(path)?, r#""first""#);
        Ok(())
    }

    #[test]
    fn a_change_is_seen_at_once_and_after_a_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let first = PreferenceFile::open(&path)?;
        let mut watching = first.watch();
        let detection = Detection {
            sensitivity: Sensitivity::High,
            pause: Pause::Long,
        };
        let large = Avatar {
            size: 140.,
            place: Place {
                output: Some("DISPLAY1".into()),
                position: Some([10., 20.]),
            },
        };
        first.change(|preferences| {
            preferences.avatars.insert("ene".into(), large.clone());
            preferences.detection = detection;
        })?;
        assert!(watching.has_changed()?);
        assert_eq!(watching.borrow_and_update().avatar("ene"), large);
        first.change(|_| {})?;
        assert!(!watching.has_changed()?, "nothing changed");

        let restarted = PreferenceFile::open(&path)?;
        assert!(
            *restarted.get() == *first.get(),
            "the device keeps its id too"
        );
        assert_eq!(restarted.get().avatar("ene"), large);
        assert_eq!(restarted.get().avatar("someone else"), Avatar::default());
        // Nothing staged is left beside it.
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_change_that_cannot_be_saved_is_not_made() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("settings");
        std::fs::create_dir(&folder)?;
        let file = PreferenceFile::open(&folder.join("desktop-v2.json"))?;
        std::fs::remove_dir_all(&folder)?;
        assert!(file.change(|preferences| preferences.eyes = true).is_err());
        assert!(!file.get().eyes);
        Ok(())
    }

    #[test]
    fn a_file_that_says_little_stands_on_the_defaults() -> Result<()> {
        let read = parse(
            br#"{"id":"device-1","avatars":{"ene":{"size":120.0}},"detection":{"sensitivity":"low"}}"#,
        )?;
        assert_eq!(read.id, "device-1");
        let large = Avatar {
            size: 120.,
            ..Avatar::default()
        };
        assert_eq!(read.avatar("ene"), large);
        let detection = Detection {
            sensitivity: Sensitivity::Low,
            ..Detection::default()
        };
        assert_eq!(read.detection, detection);
        Ok(())
    }
}
