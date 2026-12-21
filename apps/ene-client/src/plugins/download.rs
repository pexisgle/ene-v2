//! `downloads`: the programs a plugin fetches once the user enables it.
//!
//! They land in the desktop's data folder, never in the plugin folder, which
//! may be read-only. Each name keeps one folder per version, and a download is
//! used only after its size and SHA-256 matched what `plugin.json` pins;
//! anything else is an error and is thrown away.
use super::manifest::{Download, Release};
use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

/// Where each verified download of this plugin lives.
pub(super) type Installs = BTreeMap<String, PathBuf>;

const PREFIX: &str = "${download:";
/// What the download marker inside an install folder is called.
const MARKER: &str = ".ene-sha256";
/// The file a fetch streams into before it is unpacked or moved.
const PART: &str = ".ene-download";

/// The download running now, so the settings window can show how far it got and
/// stop it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Progress(Arc<Mutex<Option<Running>>>);

/// A download in flight: how far it got, and what stops it.
#[derive(Clone, Debug)]
struct Running {
    step: Step,
    cancel: CancellationToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub plugin: String,
    pub name: String,
    pub done: u64,
    pub total: u64,
}

impl Step {
    /// A short line for the settings window.
    pub(crate) fn describe(&self) -> String {
        format!(
            "{} を取得しています（{:.1} / {:.1} MB）",
            self.name,
            self.done as f64 / 1_048_576.,
            self.total as f64 / 1_048_576.
        )
    }
}

impl Progress {
    /// The download in flight, if any.
    pub(crate) fn step(&self) -> Option<Step> {
        self.0
            .lock()
            .ok()
            .and_then(|running| running.as_ref().map(|running| running.step.clone()))
    }

    /// The line the settings window shows for `plugin`, while it fetches.
    pub(crate) fn describes(&self, plugin: &str) -> Option<String> {
        let step = self.step()?;
        (step.plugin == plugin).then(|| step.describe())
    }

    /// Stops the download in flight, which leaves nothing installed. Returns
    /// whether there was one to stop.
    pub(crate) fn cancel(&self) -> bool {
        let Ok(running) = self.0.lock() else {
            return false;
        };
        let Some(running) = running.as_ref() else {
            return false;
        };
        running.cancel.cancel();
        true
    }

    fn set(&self, running: Option<Running>) {
        if let Ok(mut current) = self.0.lock() {
            *current = running;
        }
    }

    fn begin(&self, plugin: &str, name: &str, total: u64, cancel: &CancellationToken) {
        self.set(Some(Running {
            step: Step {
                plugin: plugin.to_owned(),
                name: name.to_owned(),
                done: 0,
                total,
            },
            cancel: cancel.clone(),
        }));
    }

    fn advance(&self, done: u64) {
        if let Ok(mut current) = self.0.lock()
            && let Some(running) = current.as_mut()
        {
            running.step.done = done;
        }
    }
}

#[cfg(test)]
impl Progress {
    /// A handle that reports a download in flight part-way through, for the
    /// settings rows that show one.
    pub(crate) fn reporting(plugin: &str, name: &str, done: u64, total: u64) -> Self {
        let progress = Self::default();
        progress.begin(plugin, name, total, &CancellationToken::new());
        progress.advance(done);
        progress
    }
}

/// Installs every download `names` lists and returns where each one is. A
/// plugin whose platform is not offered, or whose download fails its checks,
/// cannot be used, so the error says why.
pub(super) async fn install(
    data: &Path,
    plugin: &str,
    downloads: &BTreeMap<String, Download>,
    names: &[String],
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<Installs> {
    let mut installs = Installs::new();
    for name in names {
        let dir = one(data, plugin, name, downloads, progress, cancel).await?;
        installs.insert(name.clone(), dir);
    }
    Ok(installs)
}

async fn one(
    data: &Path,
    plugin: &str,
    name: &str,
    downloads: &BTreeMap<String, Download>,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let download = downloads
        .get(name)
        .with_context(|| format!("the plugin does not declare a download named {name}"))?;
    let platform = super::manifest::platform();
    let release = download
        .releases
        .get(&platform)
        .with_context(|| format!("{name} is not available for {platform} on this desktop"))?;
    let root = data.join("downloads").join(plugin).join(name);
    let installed = root.join(&download.version);
    if verified(&installed, &release.sha256) {
        prune(&root, &download.version)?;
        return Ok(installed);
    }
    tokio::fs::create_dir_all(&root).await?;
    let staging = tempfile::tempdir_in(&root).context("cannot stage the download")?;
    progress.begin(plugin, name, release.size, cancel);
    let fetched = fetch(
        &release.url,
        name,
        staging.path(),
        release,
        progress,
        cancel,
    )
    .await;
    progress.set(None);
    fetched?;
    let unpacked = {
        let (file, dir) = (staging.path().join(PART), staging.path().to_owned());
        let (url, fallback) = (release.url.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || unpack(&file, &dir, &url, &fallback))
            .await
            .context("the unpacking task stopped")?
    };
    unpacked?;
    let marker = staging.path().join(MARKER);
    std::fs::write(&marker, release.sha256.as_bytes())
        .context("cannot write the download marker")?;
    if installed.exists() {
        tokio::fs::remove_dir_all(&installed).await?;
    }
    tokio::fs::rename(staging.keep(), &installed)
        .await
        .context("cannot install the download")?;
    prune(&root, &download.version)?;
    tracing::info!(
        plugin,
        download = name,
        version = download.version,
        "installed a download"
    );
    Ok(installed)
}

/// Whether `dir` holds the bytes whose hash is `sha256`.
fn verified(dir: &Path, sha256: &str) -> bool {
    std::fs::read(dir.join(MARKER)).is_ok_and(|marker| marker == sha256.as_bytes())
}

/// Removes the versions the plugin no longer pins, and abandoned staging
/// folders from a download that was interrupted.
fn prune(root: &Path, version: &str) -> Result<()> {
    for entry in std::fs::read_dir(root)?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy() == version {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Streams the release into `dir`, checking its size and SHA-256 as it goes.
async fn fetch(
    url: &str,
    name: &str,
    dir: &Path,
    release: &Release,
    progress: &Progress,
    cancel: &CancellationToken,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .build()
        .context("cannot start a download")?;
    let mut response = tokio::select! {
        () = cancel.cancelled() => bail!("cancelled"),
        response = client.get(url).send() => response.context("cannot reach the download")?,
    };
    ensure!(
        response.status().is_success(),
        "the download of {name} answered {}",
        response.status()
    );
    let mut file = tokio::fs::File::create(dir.join(PART))
        .await
        .context("cannot write the download")?;
    let mut hash = Sha256::new();
    let mut done = 0u64;
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => bail!("cancelled"),
            chunk = response.chunk() => chunk.context("the download stopped")?,
        };
        let Some(chunk) = chunk else { break };
        done += chunk.len() as u64;
        ensure!(
            done <= release.size,
            "the download of {name} is larger than the {} bytes it declares",
            release.size
        );
        file.write_all(&chunk)
            .await
            .context("cannot write the download")?;
        hash.update(&chunk);
        progress.advance(done);
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    ensure!(
        done == release.size,
        "the download of {name} is {done} bytes, not the {} it declares",
        release.size
    );
    ensure!(
        hex(&hash.finalize()) == release.sha256,
        "the download of {name} does not match its sha256"
    );
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Turns the fetched file into what the server runs: an archive is unpacked
/// into `dir`, anything else becomes one file named after the URL.
fn unpack(file: &Path, dir: &Path, url: &str, fallback: &str) -> Result<()> {
    match kind(url) {
        Some(Kind::Zip) => {
            unzip(file, dir)?;
            std::fs::remove_file(file)?;
            flatten(dir)?;
        }
        Some(Kind::TarGz) => {
            untar(file, dir)?;
            std::fs::remove_file(file)?;
            flatten(dir)?;
        }
        None => {
            let target = dir.join(url_name(url).unwrap_or_else(|| fallback.to_owned()));
            std::fs::rename(file, &target)?;
            executable(&target)?;
        }
    }
    Ok(())
}

/// The archive format the URL names, if it names one.
fn kind(url: &str) -> Option<Kind> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if path.ends_with(".zip") {
        Some(Kind::Zip)
    } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
        Some(Kind::TarGz)
    } else {
        None
    }
}

/// Lifts the contents of a single top-level folder, which is how most
/// releases are packed, so `${download:<name>}/tool` finds the program.
fn flatten(dir: &Path) -> Result<()> {
    let entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
    let [only] = entries.as_slice() else {
        return Ok(());
    };
    if !only.file_type()?.is_dir() {
        return Ok(());
    }
    let inner = only.path();
    for entry in std::fs::read_dir(&inner)?.flatten() {
        std::fs::rename(entry.path(), dir.join(entry.file_name()))?;
    }
    std::fs::remove_dir(&inner)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Kind {
    Zip,
    TarGz,
}

fn unzip(file: &Path, dir: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(file)?)?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(path) = entry.enclosed_name() else {
            bail!("the archive holds a path outside its folder");
        };
        let target = dir.join(path);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::fs::File::create(&target)?;
        std::io::copy(&mut entry, &mut out)?;
        out.flush()?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

fn untar(file: &Path, dir: &Path) -> Result<()> {
    let gzip = flate2::read::GzDecoder::new(std::fs::File::open(file)?);
    let mut archive = tar::Archive::new(gzip);
    archive.set_preserve_permissions(true);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() && !entry.header().entry_type().is_dir() {
            continue;
        }
        let path = entry
            .path()
            .context("the archive holds an unreadable path")?
            .to_path_buf();
        ensure!(
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
            "the archive holds a path outside its folder"
        );
        entry.unpack(dir.join(path))?;
    }
    Ok(())
}

/// The last part of the URL, if it is a plain file name.
fn url_name(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next()?;
    (!name.is_empty()
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    .then(|| name.to_owned())
}

/// Single files run; the desktop starts them directly.
fn executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        std::fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The download names `text` refers to.
pub(super) fn references(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(PREFIX) {
        let after = &rest[start + PREFIX.len()..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        {
            found.push(name);
        }
        rest = &after[end..];
    }
    found
}

/// Replaces every `${download:<name>}` in `text` with the folder that download
/// was installed into, and `${data}` with the plugin's own data folder. Any
/// other `${…}` is refused: a variable this build does not know would reach the
/// server as literal text, and it would then fail in a way nobody can read.
pub(super) fn expand(text: &str, installs: &Installs, data: &Path) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .with_context(|| format!("{text} has an unfinished ${{…}}"))?;
        let name = &after[..end];
        if name == "data" {
            out.push_str(&data.to_string_lossy());
        } else if let Some(name) = name.strip_prefix("download:") {
            let dir = installs
                .get(name)
                .with_context(|| format!("{name} was not downloaded for this desktop"))?;
            out.push_str(&dir.to_string_lossy());
        } else {
            bail!("${{{name}}} is not a variable this desktop knows");
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_names_are_found_and_filled_in() {
        assert_eq!(references("a ${download:tool}/x"), ["tool"]);
        assert_eq!(
            references("${download:one}:${download:two}"),
            ["one", "two"]
        );
        assert!(references("${download:}").is_empty(), "an empty name");
        assert!(
            references("${download:../x}").is_empty(),
            "a name that leaves the folder"
        );
        assert!(references("nothing").is_empty(), "no download at all");
        assert!(
            references("${data}/tool").is_empty(),
            "the plugin's own folder is not a download"
        );
        let installs = Installs::from([("tool".to_owned(), PathBuf::from("/data/tool/1.0"))]);
        let private = Path::new("/data/plugins-data/party");
        assert_eq!(
            expand("${download:tool}/tool", &installs, private)
                .ok()
                .as_deref(),
            Some("/data/tool/1.0/tool")
        );
        assert!(expand("${download:missing}", &installs, private).is_err());
        assert!(expand("${download:tool", &installs, private).is_err());
        // A plugin's own folder is written as a whole word, wherever it goes.
        assert_eq!(
            expand("${data}/config", &installs, private).ok().as_deref(),
            Some("/data/plugins-data/party/config")
        );
        assert_eq!(
            expand("HOME=${data}", &installs, private).ok().as_deref(),
            Some("HOME=/data/plugins-data/party")
        );
        // A variable this desktop does not know is refused rather than passed
        // to the server as text.
        assert!(expand("${home}/config", &installs, private).is_err());
        assert!(expand("${datadir}", &installs, private).is_err());
        assert_eq!(
            expand("no variables", &installs, private).ok().as_deref(),
            Some("no variables")
        );
    }

    #[test]
    fn a_url_names_the_file_a_release_is_stored_as() {
        assert_eq!(
            url_name("https://x/y/tool.exe").as_deref(),
            Some("tool.exe")
        );
        assert_eq!(
            url_name("https://x/y/tool?token=1").as_deref(),
            Some("tool")
        );
        assert!(url_name("https://x/y/").is_none());
        assert!(url_name("https://x/y/na me").is_none());
    }
}
