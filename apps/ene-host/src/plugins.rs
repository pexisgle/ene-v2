//! Host plugins: folders under `<state>/plugins/`, and the host's own
//! `host-plugins` folder beside its executable, each declared by a `plugin.json`.
//! A folder found on disk starts disabled, and a plugin that ships with the host
//! is switched the same way but cannot be replaced or removed.

mod change;
mod hooks;
pub(crate) mod manifest;
mod provider;
#[cfg(test)]
mod tests;

pub(crate) use change::{delete_plugin, install, put_plugin};
pub(crate) use manifest::Manifest;

use crate::{credentials::Credentials, running::Slots, store};
use anyhow::{Context as _, Result};
use ene_rpc as w;
use ene_sidecar::template;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The plugins of one host: their folders, what a person decided about each, and
/// what they run.
#[derive(Clone)]
pub(crate) struct Plugins(Arc<Inner>);

struct Inner {
    db: SqlitePool,
    state: PathBuf,
    programs: Slots<provider::Program>,
    /// Read by every event its hooks run for, in the folders of their plugins.
    hooks: tokio::sync::RwLock<()>,
    /// One plugin is changed at a time, since a change waits for the disk and the
    /// keychain away from the actor.
    changing: tokio::sync::Mutex<()>,
}

/// What the person decided about one plugin: its switch, and what they filled in
/// for its settings.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    enabled: bool,
    values: BTreeMap<String, String>,
    /// The keychain slot of each sensitive setting's value.
    secrets: BTreeMap<String, String>,
}

impl store::Record for Kept {
    const KIND: &'static str = "plugin";
}

/// A plugin folder on disk with what the person decided about it.
pub(crate) struct Installed {
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// The `plugin.json` bytes, so an edit to the file is told apart.
    bytes: Vec<u8>,
    bundled: bool,
    kept: Kept,
}

impl Installed {
    pub(crate) fn enabled(&self) -> bool {
        self.kept.enabled
    }

    /// The id the plugin is kept under and approved for as `plugin/<id>`.
    pub(crate) fn id(&self) -> &str {
        &self.manifest.id
    }

    /// The plugin as the client sees it.
    pub(crate) fn wire(&self) -> w::Plugin {
        w::Plugin {
            id: self.manifest.id.clone(),
            enabled: self.kept.enabled,
            label: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            description: self.manifest.description.clone(),
            parts: self.manifest.parts().map(Into::into).collect(),
            settings: self
                .manifest
                .user_config
                .iter()
                .map(|(key, setting)| w::PluginSetting {
                    field: Some(setting.field(key)).into(),
                    value: self.kept.values.get(key).cloned().unwrap_or_default(),
                    configured: self.configured(key),
                    missing: self.lacks(key, setting),
                    ..Default::default()
                })
                .collect(),
            bundled: self.bundled,
            ..Default::default()
        }
    }

    /// Whether the person filled this setting in.
    fn configured(&self, key: &str) -> bool {
        self.kept.values.contains_key(key) || self.kept.secrets.contains_key(key)
    }

    /// What the placeholders of the plugin's servers stand for, by name, but for the
    /// secrets the keychain holds.
    fn values(&self) -> BTreeMap<String, String> {
        self.manifest
            .user_config
            .iter()
            .filter(|(key, _)| !self.kept.secrets.contains_key(*key))
            .map(|(key, setting)| {
                let value = self.kept.values.get(key).or(setting.default.as_ref());
                (
                    manifest::placeholder(key),
                    value.cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    /// Whether the servers wait for this setting.
    fn lacks(&self, key: &str, setting: &manifest::Setting) -> bool {
        setting.required && setting.default.is_none() && !self.configured(key)
    }

    /// Whether every setting the servers wait for has a value.
    fn filled_in(&self) -> bool {
        let mut declared = self.manifest.user_config.iter();
        !declared.any(|(key, setting)| self.lacks(key, setting))
    }

    /// The MCP server `name` as the host offers it: with every tool it has, and
    /// with its secrets still in the keychain.
    fn server(&self, name: &str, server: &manifest::Server) -> Result<crate::mcp::Server> {
        let label = if self.manifest.mcp_servers.len() > 1 {
            format!("{} / {name}", self.manifest.name)
        } else {
            self.manifest.name.clone()
        };
        Ok(crate::mcp::Server {
            receiver: receiver(self.id(), Some(name)),
            label,
            tools: Vec::new(),
            trusted_read_only: true,
            // A secret that is saved again is in another slot, so it is another
            // digest although the secret itself is never read.
            digest: store::fingerprint(&(&self.bytes, &self.kept))?,
            origin: crate::mcp::Origin::Plugin {
                command: server.launch(&self.dir, &self.values())?,
                secrets: self.kept.secrets.clone(),
            },
        })
    }
}

/// What a plugin's tools are approved for: the plugin, and one of its servers.
fn receiver(id: &str, server: Option<&str>) -> String {
    match server {
        Some(server) => format!("plugin/{id}.{server}"),
        None => format!("plugin/{id}"),
    }
}

impl Plugins {
    pub(crate) fn new(db: SqlitePool, state: PathBuf) -> Self {
        Self(Arc::new(Inner {
            db,
            state,
            programs: Slots::default(),
            hooks: Default::default(),
            changing: Default::default(),
        }))
    }

    /// The plugins on disk with what was decided for each; one with no record yet
    /// is disabled. Nothing here reads the keychain: a saved secret is known by its
    /// slot.
    pub(crate) async fn installed(&self) -> Result<Vec<Installed>> {
        let mut db = self.0.db.acquire().await?;
        let mut plugins = folders(&self.0.state).await?;
        for plugin in &mut plugins {
            plugin.kept = store::get::<Kept>(&mut db, plugin.id())
                .await?
                .unwrap_or_default();
        }
        Ok(plugins)
    }

    /// The enabled plugins, in id order.
    pub(crate) async fn enabled(&self) -> Result<Vec<Installed>> {
        let mut plugins = self.installed().await?;
        plugins.retain(Installed::enabled);
        Ok(plugins)
    }

    /// The installed plugin with this id, when there is one.
    async fn find(&self, id: &str) -> Result<Option<Installed>> {
        let mut plugins = self.installed().await?.into_iter();
        Ok(plugins.find(|plugin| plugin.id() == id))
    }

    /// Every MCP server the enabled plugins offer. A plugin whose settings leave a
    /// required value empty offers nothing until it is filled in.
    pub(crate) async fn servers(&self) -> Result<Vec<crate::mcp::Server>> {
        let mut servers = Vec::new();
        for plugin in self.enabled().await? {
            if !plugin.filled_in() {
                continue;
            }
            for (name, server) in &plugin.manifest.mcp_servers {
                match plugin.server(name, server) {
                    Ok(server) => servers.push(server),
                    Err(error) => {
                        tracing::warn!(plugin_id = %plugin.id(), server = %name, %error, "plugin server does not launch");
                    }
                }
            }
        }
        Ok(servers)
    }

    /// Drops what was decided for the plugins whose folder is gone, so one that comes
    /// back with other contents starts disabled, and answers the keychain slots
    /// nothing names any more.
    pub(crate) async fn forget_vanished(&self) -> Result<Vec<String>> {
        let found = folders(&self.0.state).await?;
        let mut db = self.0.db.acquire().await?;
        let mut unused = Vec::new();
        for id in store::ids::<Kept>(&mut db).await? {
            if !found.iter().any(|plugin| plugin.id() == id) {
                unused.extend(forget(&mut db, &id).await?);
            }
        }
        Ok(unused)
    }
}

/// The environment a plugin's server is started with: the placeholders `command`
/// still holds become the secrets in `slots`. Only a server that starts reads
/// them.
pub(crate) async fn environment(
    credentials: &Credentials,
    command: &w::Command,
    slots: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    let mut secrets = BTreeMap::new();
    for (key, slot) in slots {
        secrets.insert(manifest::placeholder(key), credentials.read(slot).await?);
    }
    let env = command.env.iter();
    Ok(env
        .map(|(name, value)| (name.clone(), template::fill(value, &secrets)))
        .collect())
}

/// The plugins on disk: the folders the person installs, then the host's own.
/// What the host ships with wins over an installed copy of the same id.
async fn folders(state: &Path) -> Result<Vec<Installed>> {
    let roots =
        std::iter::once((state.join("plugins"), false)).chain(bundled_root().map(|r| (r, true)));
    tokio::task::spawn_blocking(move || {
        let mut found: Vec<Installed> = roots
            .flat_map(|(root, bundled)| match std::fs::read_dir(root) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|dir| dir.join("plugin.json").is_file())
                    .filter_map(|dir| declared(dir, bundled))
                    .collect(),
                Err(_) => Vec::new(),
            })
            .collect();
        // Installing refuses an id the host ships, so the sort only settles
        // which copy of an id that is there already stays.
        found.sort_by_key(|plugin| (plugin.manifest.id.clone(), !plugin.bundled));
        found.dedup_by(|next, first| {
            let same = first.manifest.id == next.manifest.id;
            if same {
                tracing::warn!(dir = %next.dir.display(), "a second plugin folder has this id");
            }
            same
        });
        found
    })
    .await
    .context("plugin discovery stopped")
}

/// The plugin `dir` declares, when its `plugin.json` loads and names it.
fn declared(dir: PathBuf, bundled: bool) -> Option<Installed> {
    let (manifest, bytes) = match Manifest::read_with_bytes(&dir) {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "plugin.json does not load");
            return None;
        }
    };
    if dir.file_name() != Some(manifest.id.as_ref()) {
        tracing::warn!(dir = %dir.display(), "plugin folder is not named after its id");
        return None;
    }
    Some(Installed {
        manifest,
        dir,
        bytes,
        bundled,
        kept: Kept::default(),
    })
}

/// `<dir of the host executable>/host-plugins`, or in a debug build this
/// repository's own when the executable has no copy.
fn bundled_root() -> Option<PathBuf> {
    let beside = exe_dir().map(|dir| dir.join("host-plugins"));
    if beside.as_ref().is_some_and(|dir| dir.is_dir()) {
        return beside;
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins");
    (cfg!(debug_assertions) && repository.is_dir()).then_some(repository)
}

/// The folder the host executable sits in.
pub(crate) fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_owned)
}

/// Drops what was decided for one plugin, answering the keychain slots nothing
/// names any more.
async fn forget(db: &mut SqliteConnection, id: &str) -> Result<Vec<String>> {
    let kept = store::get::<Kept>(db, id).await?.unwrap_or_default();
    store::delete::<Kept>(db, id).await?;
    Ok(kept.secrets.into_values().collect())
}

/// Marks a plugin enabled in a state nothing runs, which its hooks and its
/// providers are then offered from.
#[cfg(test)]
impl Plugins {
    pub(crate) async fn keep_enabled(&self, id: &str) -> Result<()> {
        store::put(
            &mut *self.0.db.acquire().await?,
            id,
            &Kept {
                enabled: true,
                ..Default::default()
            },
        )
        .await
    }
}
