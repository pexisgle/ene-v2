//! Which plugin folders exist and which of them run.
//!
//! Plugins come from three places, the later winning for the same id: the
//! folder beside the executable (bundled, on unless turned off), the data
//! folder (added by the user, on once they enable it) and `--plugin` flags
//! (on for this launch only, never saved).

use super::{
    ClientPlugin, Context, Running,
    download::megabytes,
    manifest::{self, Manifest},
};
use crate::{network::Update, preferences::PreferenceFile};
use anyhow::{Context as _, Result, bail, ensure};
use ene_sidecar::staged::{self, Staged};
use futures_util::future::join_all;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, watch};

/// A plugin as the settings list it.
#[derive(Clone)]
pub(crate) struct Row {
    pub id: String,
    pub name: String,
    pub version: String,
    pub source: Source,
    pub standing: Standing,
}

/// Whether a plugin runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// It is switched off. What switching it on would fetch and where its
    /// results would go, so the person can agree before that happens.
    Off(Option<String>),
    /// It runs, unless something it needs gave up: then this says what.
    On(Option<String>),
    /// It is switched on but did not start, for this reason.
    Failed(String),
}

#[derive(Clone)]
pub(crate) enum Change {
    Install(PathBuf),
    Enable(String, bool),
    Remove(String),
}

/// Where a plugin comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Bundled,
    User,
    Launch,
}

struct Found {
    dir: PathBuf,
    manifest: Manifest,
    source: Source,
}

/// Where plugin folders are looked for.
#[derive(Clone)]
pub(super) struct Folders {
    pub bundled: PathBuf,
    pub user: PathBuf,
    /// The folders `--plugin` names.
    pub launch: Vec<PathBuf>,
}

impl Folders {
    pub(super) fn new(data: &Path, launch: Vec<PathBuf>) -> Result<Self> {
        let packaged = std::env::current_exe()?.with_file_name("plugins");
        // A debug build runs from this repository, as it does with the assets.
        let bundled = match crate::repository() {
            Some(repository) if !packaged.is_dir() => repository.join("plugins"),
            _ => packaged,
        };
        Ok(Self {
            bundled,
            user: data.join("plugins"),
            launch,
        })
    }

    fn discover(&self) -> BTreeMap<String, Found> {
        let inside = |root: &Path| -> Vec<PathBuf> {
            let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
            entries.map(|entry| entry.path()).collect()
        };
        let mut found = BTreeMap::new();
        for (source, dirs) in [
            (Source::Bundled, inside(&self.bundled)),
            (Source::User, inside(&self.user)),
            (Source::Launch, self.launch.clone()),
        ] {
            for dir in dirs {
                match Manifest::read(&dir) {
                    Ok(manifest) => {
                        let found_here = Found {
                            dir,
                            manifest,
                            source,
                        };
                        found.insert(found_here.manifest.id.clone(), found_here);
                    }
                    // A folder nobody called a plugin is no mistake.
                    Err(_) if source != Source::Launch && !dir.join("plugin.json").exists() => {}
                    Err(error) => {
                        tracing::warn!(dir = %dir.display(), %error, "ignoring desktop plugin");
                    }
                }
            }
        }
        found
    }
}

/// The plugins of this desktop, and which of them run.
pub(super) struct Catalog {
    folders: Folders,
    context: Context,
    preferences: PreferenceFile,
    /// Whether the person turned a plugin on or off, by its id.
    chosen: BTreeMap<String, bool>,
    running: BTreeMap<String, ClientPlugin>,
    rows: Vec<Row>,
}

impl Catalog {
    pub(super) fn new(folders: Folders, context: Context, preferences: PreferenceFile) -> Self {
        let chosen = preferences.get().desktop_plugins.clone();
        Self {
            folders,
            context,
            preferences,
            chosen,
            running: BTreeMap::new(),
            rows: Vec::new(),
        }
    }

    /// Starts the enabled plugins, then makes one change after another and hears of
    /// a plugin that gave up. The rows show what came of each.
    pub(super) async fn serve(
        mut self,
        mut changes: mpsc::UnboundedReceiver<Change>,
        running: watch::Sender<Running>,
        rows: watch::Sender<Vec<Row>>,
        updates: mpsc::Sender<Update>,
    ) {
        self.resolve().await;
        loop {
            running.send_replace(self.running.values().cloned().collect());
            rows.send_replace(self.rows.clone());
            let change = tokio::select! {
                change = changes.recv() => change,
                () = self.context.gave_up.notified() => {
                    self.resolve().await;
                    continue;
                }
            };
            let Some(change) = change else {
                return;
            };
            if let Err(error) = self.change(change).await {
                tracing::warn!(%error, "a desktop plugin was not changed");
                let notice = format!("端末プラグインを変更できませんでした: {error:#}");
                let _closed = updates.send(Update::Notice(notice)).await;
            }
        }
    }

    fn enabled(&self, found: &Found) -> bool {
        let chosen = self.chosen.get(&found.manifest.id).copied();
        chosen.unwrap_or(match found.source {
            Source::Launch => true,
            // A plugin the user added runs once they enable it.
            Source::User => false,
            // A bundled plugin runs unless it says it waits to be enabled,
            // which keeps its downloads off the disk until the user agrees.
            Source::Bundled => found.manifest.enabled_by_default,
        })
    }

    /// Starts the enabled plugins that are not running yet and stops the rest.
    async fn resolve(&mut self) {
        let folders = self.folders.clone();
        let found = tokio::task::spawn_blocking(move || folders.discover()).await;
        let mut before = std::mem::take(&mut self.running);
        self.rows.clear();
        for (id, found) in found.unwrap_or_default() {
            let standing = if self.enabled(&found) {
                match self.start(before.remove(&id), found.dir).await {
                    Ok(plugin) => {
                        let unusable = plugin.unusable();
                        self.running.insert(id.clone(), plugin);
                        Standing::On(unusable)
                    }
                    Err(error) => {
                        tracing::warn!(plugin = id, %error, "desktop plugin failed to start");
                        Standing::Failed(format!("{error:#}"))
                    }
                }
            } else {
                Standing::Off(enabling(&found.manifest))
            };
            self.rows.push(Row {
                id,
                name: found.manifest.name,
                version: found.manifest.version,
                source: found.source,
                standing,
            });
        }
        join_all(before.values().map(ClientPlugin::stop)).await;
    }

    /// The plugin in `dir`: the one that runs already, unless its files changed.
    async fn start(&self, running: Option<ClientPlugin>, dir: PathBuf) -> Result<ClientPlugin> {
        let folder = dir.clone();
        let revision = tokio::task::spawn_blocking(move || manifest::revision(&folder)).await??;
        if let Some(plugin) = running {
            if plugin.0.dir == dir && plugin.0.revision == revision {
                return Ok(plugin);
            }
            plugin.stop().await;
        }
        ClientPlugin::start(dir, self.context.clone()).await
    }

    /// Makes one change. A plugin that cannot start stays off.
    async fn change(&mut self, change: Change) -> Result<()> {
        let before = self.chosen.clone();
        let changed = self.make(change).await;
        self.resolve().await;
        let started = changed?;
        let failed = self.rows.iter().find_map(|row| match &row.standing {
            Standing::Failed(reason) if started.as_ref() == Some(&row.id) => Some(reason.clone()),
            _ => None,
        });
        if let Some(reason) = failed {
            self.chosen = before;
            self.resolve().await;
            bail!("{reason}");
        }
        let chosen = self.chosen.clone();
        self.preferences.change(|now| now.desktop_plugins = chosen)
    }

    /// Puts the folders and the choices as `change` asks, and says which plugin has
    /// to start for it.
    async fn make(&mut self, change: Change) -> Result<Option<String>> {
        Ok(match change {
            Change::Install(source) => {
                let user = self.folders.user.clone();
                let copying = tokio::task::spawn_blocking(move || copied(&source, &user));
                let (id, copy) = copying.await??;
                self.stop(&id).await;
                let putting = copy.put(self.folders.user.join(&id));
                putting.await.context("cannot install the plugin")?;
                self.chosen.insert(id.clone(), true);
                Some(id)
            }
            Change::Enable(id, enable) => {
                self.chosen.insert(id.clone(), enable);
                enable.then_some(id)
            }
            Change::Remove(id) => {
                let folder = self.folders.user.join(&id);
                ensure!(
                    Manifest::read(&folder).is_ok_and(|manifest| manifest.id == id),
                    "only plugins added by the user can be removed"
                );
                self.stop(&id).await;
                let removing = staged::remove(folder);
                removing.await.context("cannot remove the plugin")?;
                self.chosen.remove(&id);
                None
            }
        })
    }

    /// Stops the plugin `id` when it runs, before its folder goes: Windows keeps the
    /// folder a process runs in.
    async fn stop(&mut self, id: &str) {
        if let Some(plugin) = self.running.remove(id) {
            plugin.stop().await;
        }
    }
}

/// What turning this plugin on does here: what it fetches, where the answers
/// of its tools go, or why it cannot run on this desktop at all.
fn enabling(manifest: &Manifest) -> Option<String> {
    let platform = manifest::platform();
    let (mut fetched, mut licences, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for (name, download) in manifest.needed() {
        if let Some(release) = download.releases.get(&platform) {
            let (version, size) = (&download.version, megabytes(release.size));
            fetched.push(format!("{name} {version}（{size:.1} MB）"));
            licences.extend(download.license.clone());
        } else {
            missing.push(name.as_str());
        }
    }
    let mut sentences = Vec::new();
    if !fetched.is_empty() {
        sentences.push(format!(
            "有効にすると {} を取得します。",
            fetched.join("、")
        ));
    }
    if !licences.is_empty() {
        sentences.push(format!("ライセンス: {}。", licences.join("、")));
    }
    if !missing.is_empty() {
        sentences.push(format!(
            "{} はこの端末（{platform}）向けの版がないため、有効にしても使えません。",
            missing.join("、")
        ));
    }
    if !manifest.mcp_servers.is_empty() {
        sentences.push("ツールの結果（画面の画像を含む）は作業モデルの提供元へ送られます。".into());
    }
    (!sentences.is_empty()).then(|| sentences.concat())
}

/// The id of the plugin in `source`, and a copy of it beside the plugins in `user`.
fn copied(source: &Path, user: &Path) -> Result<(String, Staged)> {
    let manifest = Manifest::read(source)?;
    let target = user.join(&manifest.id);
    ensure!(
        dunce::canonicalize(source).ok() != dunce::canonicalize(&target).ok(),
        "the plugin is already installed from this folder"
    );
    let staged = Staged::new_in(user)?;
    copy(source, &staged.path())?;
    Ok((manifest.id, staged))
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
