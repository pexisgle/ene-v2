//! Which plugin folders exist and which of them run.
//!
//! Plugins come from three places, the later winning for the same id: the
//! folder beside the executable (bundled, on unless turned off), the data
//! folder (added by the user, on once they enable it) and `--plugin` flags
//! (on for this launch only, never saved).
use super::{ClientPlugin, Effects, manifest::Manifest};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Preferences {
    enabled: BTreeSet<String>,
    disabled: BTreeSet<String>,
}

#[derive(Clone)]
pub(crate) struct Row {
    pub id: String,
    pub name: String,
    pub version: String,
    pub bundled: bool,
    pub enabled: bool,
    pub active: bool,
    pub removable: bool,
}

#[derive(Clone)]
pub(crate) enum Change {
    Install(PathBuf),
    Enable(String, bool),
    Remove(String),
}

#[derive(Default)]
pub(crate) struct Selection {
    pub rows: Vec<Row>,
    pub plugins: Vec<ClientPlugin>,
    pub unavailable: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Bundled,
    User,
    Launch,
}

struct Found {
    dir: PathBuf,
    manifest: Manifest,
    source: Source,
}

#[derive(Clone)]
pub(crate) struct Catalog {
    bundled: PathBuf,
    user: PathBuf,
    launch: Vec<PathBuf>,
    pub preferences: Preferences,
    effects: Effects,
    running: Arc<Mutex<BTreeMap<String, ClientPlugin>>>,
}

impl Catalog {
    pub fn new(data: &Path, preferences: Preferences, effects: Effects) -> Result<Self> {
        Ok(Self::with_roots(
            std::env::current_exe()?.with_file_name("plugins"),
            std::path::absolute(data)?.join("plugins"),
            preferences,
            effects,
        ))
    }

    pub(in crate::plugins) fn with_roots(
        bundled: PathBuf,
        user: PathBuf,
        preferences: Preferences,
        effects: Effects,
    ) -> Self {
        Self {
            bundled,
            user,
            launch: Vec::new(),
            preferences,
            effects,
            running: Arc::default(),
        }
    }

    /// Adds the folders a launch flag names, returning those without a
    /// readable `plugin.json`.
    pub fn restore(&mut self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let (usable, missing) = paths
            .iter()
            .cloned()
            .partition(|path| Manifest::read(path).is_ok());
        self.launch = usable;
        missing
    }

    fn discover(&self) -> BTreeMap<String, Found> {
        let mut found = BTreeMap::new();
        let folders = |root: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(root).map_or_else(
                |_| Vec::new(),
                |entries| entries.flatten().map(|entry| entry.path()).collect(),
            )
        };
        let sources = folders(&self.bundled)
            .into_iter()
            .map(|dir| (dir, Source::Bundled))
            .chain(
                folders(&self.user)
                    .into_iter()
                    .map(|dir| (dir, Source::User)),
            )
            .chain(self.launch.iter().map(|dir| (dir.clone(), Source::Launch)));
        for (dir, source) in sources {
            match Manifest::read(&dir) {
                Ok(manifest) => {
                    found.insert(
                        manifest.id.clone(),
                        Found {
                            dir,
                            manifest,
                            source,
                        },
                    );
                }
                Err(error) if dir.join("plugin.json").exists() => {
                    tracing::warn!(dir = %dir.display(), %error, "ignoring desktop plugin");
                }
                Err(_) => {}
            }
        }
        found
    }

    fn enabled(&self, found: &Found) -> bool {
        let id = &found.manifest.id;
        match found.source {
            Source::Launch => true,
            Source::Bundled => !self.preferences.disabled.contains(id),
            Source::User => self.preferences.enabled.contains(id),
        }
    }

    /// Starts the enabled plugins that are not running yet and stops the rest.
    pub async fn resolve(&self) -> Selection {
        let found = {
            let this = self.clone();
            tokio::task::spawn_blocking(move || this.discover())
                .await
                .unwrap_or_default()
        };
        let mut running = self.running.lock().await;
        let mut selected = Selection::default();
        let mut kept = BTreeMap::new();
        for (id, found) in found {
            let enabled = self.enabled(&found);
            let mut active = false;
            if enabled {
                let revision = {
                    let dir = found.dir.clone();
                    tokio::task::spawn_blocking(move || super::manifest::revision(&dir))
                        .await
                        .ok()
                        .and_then(Result::ok)
                };
                let current = running.remove(&id).filter(|plugin| {
                    plugin.0.dir == found.dir && Some(&plugin.0.revision) == revision.as_ref()
                });
                let plugin = match current {
                    Some(plugin) => Ok(plugin),
                    None => ClientPlugin::start(found.dir.clone(), self.effects.clone()).await,
                };
                match plugin {
                    Ok(plugin) => {
                        active = true;
                        selected.plugins.push(plugin.clone());
                        kept.insert(id.clone(), plugin);
                    }
                    Err(error) => {
                        tracing::warn!(plugin = id, %error, "desktop plugin failed to start");
                        selected.unavailable = true;
                    }
                }
            }
            selected.rows.push(Row {
                id,
                name: found.manifest.name,
                version: found.manifest.version,
                bundled: found.source == Source::Bundled,
                enabled,
                active,
                removable: found.source == Source::User,
            });
        }
        *running = kept;
        selected
    }

    /// Passes a desktop event to every running plugin's `ene.on` handlers.
    pub async fn emit(&self, name: &str, data: &serde_json::Value) {
        for plugin in self.running.lock().await.values() {
            plugin.emit(name, data.clone());
        }
    }

    pub async fn change(&mut self, change: Change) -> Result<Selection> {
        let expected = match change {
            Change::Install(source) => {
                let user = self.user.clone();
                let id = tokio::task::spawn_blocking(move || install(&source, &user)).await??;
                self.preferences.disabled.remove(&id);
                self.preferences.enabled.insert(id.clone());
                Some(id)
            }
            Change::Enable(id, enable) => {
                if enable {
                    self.preferences.disabled.remove(&id);
                    self.preferences.enabled.insert(id.clone());
                } else {
                    self.preferences.enabled.remove(&id);
                    self.preferences.disabled.insert(id.clone());
                }
                enable.then_some(id)
            }
            Change::Remove(id) => {
                let folder = self.user.join(&id);
                ensure!(
                    Manifest::read(&folder).is_ok_and(|manifest| manifest.id == id),
                    "only plugins added by the user can be removed"
                );
                tokio::fs::remove_dir_all(folder).await?;
                self.preferences.enabled.remove(&id);
                None
            }
        };
        let selected = self.resolve().await;
        if let Some(id) = expected {
            ensure!(
                selected.rows.iter().any(|row| row.id == id && row.active),
                "the plugin could not start"
            );
        }
        Ok(selected)
    }
}

/// Copies a plugin folder into the data folder, replacing an older copy.
fn install(source: &Path, user: &Path) -> Result<String> {
    let manifest = Manifest::read(source)?;
    std::fs::create_dir_all(user)?;
    let target = user.join(&manifest.id);
    ensure!(
        dunce::canonicalize(source).ok() != dunce::canonicalize(&target).ok(),
        "the plugin is already installed from this folder"
    );
    let staging = tempfile::tempdir_in(user)?;
    copy(source, staging.path())?;
    if target.exists() {
        std::fs::remove_dir_all(&target)?;
    }
    std::fs::rename(staging.keep(), &target).context("cannot install the plugin")?;
    Ok(manifest.id)
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
