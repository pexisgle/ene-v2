//! `downloads`: the programs a plugin fetches once the user enables it.
//!
//! They land in the desktop's data folder, never in the plugin folder, which
//! may be read-only. Each name keeps the one download `plugin.json` pins for this
//! platform, in a folder called by its SHA-256.

use super::{
    Context,
    manifest::{self, Download, Manifest},
};
use anyhow::{Context as _, Result};
use ene_sidecar::download;
use std::{collections::BTreeMap, fmt, path::PathBuf};
use tokio_util::sync::CancellationToken;

/// A download that runs now, for the settings window to show and stop.
#[derive(Clone, Debug)]
pub(crate) struct Fetching {
    /// The plugin that needs it.
    pub plugin: String,
    name: String,
    /// The bytes that are here, and how many there will be.
    done: u64,
    total: u64,
    cancel: CancellationToken,
}

impl Fetching {
    /// Stops it, which leaves nothing installed.
    pub(crate) fn stop(&self) {
        self.cancel.cancel();
    }
}

impl fmt::Display for Fetching {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (done, total) = (megabytes(self.done), megabytes(self.total));
        write!(
            f,
            "{} を取得しています（{done:.1} / {total:.1} MB）",
            self.name
        )
    }
}

pub(super) fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.
}

/// Installs what the servers of this desktop need, and returns the folder of
/// each by the name `plugin.json` fills it in under. A plugin whose download is
/// not offered here, or fails its checks, cannot be used, so the error says why.
pub(super) async fn install(
    context: &Context,
    manifest: &Manifest,
) -> Result<BTreeMap<String, String>> {
    let mut folders = BTreeMap::new();
    for (name, download) in manifest.needed() {
        let folder = one(context, &manifest.id, name, download).await;
        let folder = folder.with_context(|| format!("cannot install {name}"))?;
        let folder = folder.to_string_lossy().into_owned();
        folders.insert(format!("{}{name}", manifest::DOWNLOAD), folder);
    }
    Ok(folders)
}

async fn one(context: &Context, plugin: &str, name: &str, wanted: &Download) -> Result<PathBuf> {
    let platform = manifest::platform();
    let release = wanted.releases.get(&platform);
    let release = release.with_context(|| format!("it is not available for {platform}"))?;
    let dir = context.data.join("downloads").join(plugin).join(name);
    let dir = dir.join(&*release.sha256);
    if dir.is_dir() {
        return Ok(dir);
    }
    let cancel = CancellationToken::new();
    context.fetching.send_replace(Some(Fetching {
        plugin: plugin.to_owned(),
        name: name.to_owned(),
        done: 0,
        total: release.size,
        cancel: cancel.clone(),
    }));
    let progress = |done| {
        context.fetching.send_modify(|fetching| {
            if let Some(fetching) = fetching {
                fetching.done = done;
            }
        });
    };
    let installing = download::install(std::slice::from_ref(release), &dir, progress);
    let installed = cancel.run_until_cancelled(installing).await;
    context.fetching.send_replace(None);
    installed.context("cancelled")??;
    if let Err(error) = download::keep_only(&dir).await {
        tracing::warn!(%error, plugin, name, "an old download could not be deleted");
    }
    tracing::info!(
        plugin,
        name,
        version = wanted.version,
        "installed a download"
    );
    Ok(dir)
}
