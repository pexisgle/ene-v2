//! Select desktop entrypoints from the application and data plugin directories.
use super::ClientPlugin;
use anyhow::{Context as _, Result, ensure};
use ene_plugin::Target;
use ene_plugin_runtime::{Package, PluginRoots};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Preferences {
    // Imported revisions are immutable. Keeping only an ID/digest avoids trusting a saved path.
    installed: BTreeMap<String, String>,
    disabled: BTreeSet<String>,
}

#[derive(Clone)]
pub(crate) struct Row {
    pub id: String,
    pub name: String,
    pub version: String,
    revision: String,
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

#[derive(Clone)]
pub(crate) struct Catalog {
    roots: Arc<PluginRoots>,
    pub preferences: Preferences,
    // Command-line selections are never included in preferences sent back to the settings window.
    launch: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct Selection {
    pub rows: Vec<Row>,
    pub plugins: Vec<ClientPlugin>,
    pub unavailable: bool,
}

fn is_client(package: &Package) -> bool {
    package
        .manifest
        .entrypoints
        .iter()
        .any(|entry| entry.target == Target::Client)
}

fn precedence(a: &str, b: &str) -> Ordering {
    match (Version::parse(a).ok(), Version::parse(b).ok()) {
        (Some(a), Some(b)) => a.cmp_precedence(&b),
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

impl Catalog {
    pub fn new(roots: PluginRoots, preferences: Preferences) -> Self {
        Self {
            roots: Arc::new(roots),
            preferences,
            launch: BTreeMap::new(),
        }
    }

    /// A launch flag and a pre-migration selection both explicitly name an import source.
    pub fn restore(&mut self, paths: &[PathBuf], launch: bool) -> Vec<PathBuf> {
        let mut missing = Vec::new();
        for path in paths {
            let result = self.roots.import(path).and_then(|package| {
                ensure!(is_client(&package), "package has no desktop entrypoints");
                Ok(package)
            });
            match result {
                Ok(package) => {
                    let versions = if launch {
                        &mut self.launch
                    } else {
                        &mut self.preferences.installed
                    };
                    // Multiple legacy paths could retain old releases of the same package.
                    let keep = versions
                        .get(&package.manifest.id)
                        .and_then(|digest| {
                            self.roots
                                .load(&self.roots.user.join(&package.manifest.id).join(digest))
                                .ok()
                        })
                        .is_some_and(|old| {
                            precedence(&package.manifest.version, &old.manifest.version)
                                != Ordering::Greater
                        });
                    if !keep {
                        versions.insert(package.manifest.id, package.revision);
                    }
                }
                Err(_) => missing.push(path.clone()),
            }
        }
        missing
    }

    fn candidates(&self) -> Result<BTreeMap<String, Vec<Package>>> {
        let mut found = self.roots.discover()?;
        // Stable sorting below keeps the approved release, then the bundled one, on a tie.
        found.sort_by_key(|p| !p.root.starts_with(&self.roots.bundled));
        let registered = self
            .preferences
            .installed
            .iter()
            .chain(&self.launch)
            .filter_map(|(id, digest)| {
                let p = self
                    .roots
                    .load(&self.roots.user.join(id).join(digest))
                    .ok()?;
                (p.manifest.id == *id && p.revision == *digest).then_some(p)
            });
        let mut by_id: BTreeMap<String, Vec<Package>> = BTreeMap::new();
        for p in registered.chain(found).filter(is_client) {
            by_id.entry(p.manifest.id.clone()).or_default().push(p);
        }
        for group in by_id.values_mut() {
            group.sort_by(|a, b| precedence(&b.manifest.version, &a.manifest.version));
            group.dedup_by(|a, b| a.revision == b.revision);
        }
        Ok(by_id)
    }

    pub async fn resolve(&self, cancel: &CancellationToken) -> Result<Selection> {
        let this = self.clone();
        let groups = tokio::task::spawn_blocking(move || this.candidates()).await??;
        let mut selected = Selection::default();
        for (id, group) in groups {
            let enabled = !self.preferences.disabled.contains(&id);
            let mut candidate = &group[0];
            let mut active = false;
            if enabled {
                for p in &group {
                    if let Ok(entries) = ClientPlugin::entries(p, cancel).await
                        && ClientPlugin::can_add(&selected.plugins, &entries)
                    {
                        selected.plugins.extend(entries);
                        active = true;
                        candidate = p;
                        break;
                    }
                    selected.unavailable = true;
                }
            }
            selected.rows.push(Row {
                removable: self.preferences.installed.contains_key(&id),
                id,
                name: candidate.manifest.name.clone(),
                version: candidate.manifest.version.clone(),
                revision: candidate.revision.clone(),
                bundled: candidate.root.starts_with(&self.roots.bundled),
                enabled,
                active,
            });
        }
        Ok(selected)
    }

    pub async fn change(
        &mut self,
        change: Change,
        cancel: &CancellationToken,
    ) -> Result<Selection> {
        let previous = self.resolve(cancel).await?;
        let expected = match change {
            Change::Install(source) => {
                let roots = self.roots.clone();
                let package = tokio::task::spawn_blocking(move || roots.import(&source)).await??;
                ClientPlugin::entries(&package, cancel).await?;
                let id = package.manifest.id.clone();
                if let Some(row) = previous.rows.iter().find(|row| row.id == id) {
                    let same = row.revision == package.revision;
                    ensure!(
                        same || precedence(&package.manifest.version, &row.version)
                            == Ordering::Greater,
                        "replacement must be newer"
                    );
                }
                self.preferences
                    .installed
                    .insert(id.clone(), package.revision.clone());
                Some((id, Some(package.revision)))
            }
            Change::Enable(id, enable) => {
                if enable {
                    self.preferences.disabled.remove(&id);
                } else {
                    self.preferences.disabled.insert(id.clone());
                }
                enable.then_some((id, None))
            }
            Change::Remove(id) => {
                self.preferences.installed.remove(&id);
                None
            }
        };
        let selected = self.resolve(cancel).await?;
        if let Some((id, revision)) = expected {
            let row = selected
                .rows
                .iter()
                .find(|row| row.id == id)
                .context("unavailable desktop package")?;
            ensure!(
                !row.enabled || row.active && revision.is_none_or(|digest| digest == row.revision),
                "desktop entrypoints conflict"
            );
            ensure!(
                previous
                    .rows
                    .iter()
                    .filter(|old| old.active && old.id != id)
                    .all(|old| selected
                        .rows
                        .iter()
                        .any(|new| new.id == old.id && new.active)),
                "desktop entrypoints conflict"
            );
        }
        Ok(selected)
    }
}

#[cfg(test)]
mod tests;
