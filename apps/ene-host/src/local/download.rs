//! Resumable, verified downloads and safe archive extraction.
//!
//! A file is written to `<name>.partial`, hashed as it arrives (including the
//! part kept from an earlier attempt) and renamed into place only when its
//! size and SHA-256 match. Redirects are followed by hand so every hop stays
//! on HTTPS and on an address the host may reach.
use super::source::Artifact;
use anyhow::{Context as _, Result, bail, ensure};
use futures_util::StreamExt as _;
use sha2::{Digest as _, Sha256};
use std::path::{Component, Path, PathBuf};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

const MAX_REDIRECTS: usize = 8;

/// Downloads `artifact` to `destination`, reporting the bytes written so far.
pub(crate) async fn fetch(
    http: &reqwest::Client,
    artifact: &Artifact,
    destination: &Path,
    progress: &(dyn Fn(u64) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<()> {
    if verify(destination, &artifact.sha256).await? {
        progress(artifact.size);
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let partial = partial_path(destination);
    let mut hasher = Sha256::new();
    let mut have = hash_existing(&partial, &mut hasher).await?;
    if artifact.size > 0 && have > artifact.size {
        tokio::fs::remove_file(&partial).await?;
        hasher = Sha256::new();
        have = 0;
    }
    let response = request(http, &artifact.url, have).await?;
    let resumed = response.status() == http::StatusCode::PARTIAL_CONTENT;
    if !resumed && have > 0 {
        hasher = Sha256::new();
        have = 0;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(&partial)
        .await?;
    progress(have);
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => {
                file.flush().await?;
                bail!(crate::error::ApiError(connectrpc::ErrorCode::Canceled, "download cancelled"));
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|_| {
            crate::error::ApiError(connectrpc::ErrorCode::Unavailable, "download interrupted")
        })?;
        have += chunk.len() as u64;
        ensure!(
            artifact.size == 0 || have <= artifact.size,
            "download is larger than announced"
        );
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        progress(have);
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    let digest = hex::encode(hasher.finalize());
    if digest != artifact.sha256 || (artifact.size > 0 && have != artifact.size) {
        tokio::fs::remove_file(&partial).await?;
        bail!(crate::error::ApiError(
            connectrpc::ErrorCode::DataLoss,
            "downloaded file does not match its published checksum"
        ));
    }
    tokio::fs::rename(&partial, destination).await?;
    Ok(())
}

/// Downloads a small `artifact` into memory, refusing it unless it matches its
/// digest and is at most `limit` bytes.
pub(crate) async fn small(
    http: &reqwest::Client,
    artifact: &Artifact,
    limit: usize,
) -> Result<Vec<u8>> {
    let response = request(http, &artifact.url, 0).await?;
    let body = crate::model::bounded_body(response, limit).await?;
    ensure!(
        hex::encode(Sha256::digest(&body)) == artifact.sha256,
        crate::error::ApiError(
            connectrpc::ErrorCode::DataLoss,
            "downloaded file does not match its published checksum"
        )
    );
    Ok(body.to_vec())
}

fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_owned();
    name.push(".partial");
    destination.with_file_name(name)
}

/// Whether `path` already holds a file with `sha256`.
pub(crate) async fn verify(path: &Path, sha256: &str) -> Result<bool> {
    if !tokio::fs::try_exists(path).await? {
        return Ok(false);
    }
    let mut hasher = Sha256::new();
    hash_existing(path, &mut hasher).await?;
    Ok(hex::encode(hasher.finalize()) == sha256)
}

async fn hash_existing(path: &Path, hasher: &mut Sha256) -> Result<u64> {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return Ok(0);
    };
    let mut buffer = vec![0; 1 << 20];
    let mut total = 0;
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
}

/// Sends a GET for `url` from byte `offset`, following redirects that stay on
/// HTTPS and on addresses the host may reach.
async fn request(http: &reqwest::Client, url: &str, offset: u64) -> Result<reqwest::Response> {
    let mut url = url::Url::parse(url)?;
    for _ in 0..=MAX_REDIRECTS {
        ensure!(
            url.scheme() == "https" && ene_core::net::safe_http_url(&url),
            "download left HTTPS"
        );
        let mut builder = http
            .get(url.clone())
            .header(http::header::USER_AGENT, "ene-host");
        if offset > 0 {
            builder = builder.header(http::header::RANGE, format!("bytes={offset}-"));
        }
        let response = builder.send().await.map_err(|_| {
            crate::error::ApiError(
                connectrpc::ErrorCode::Unavailable,
                "download source unreachable",
            )
        })?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .context("redirect without a location")?;
            url = url.join(location)?;
            continue;
        }
        if status == http::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
            return Box::pin(request(http, url.as_str(), 0)).await;
        }
        if !status.is_success() {
            bail!(crate::error::status_error(Some(status)));
        }
        return Ok(response);
    }
    bail!("download redirected too many times")
}

/// Extracts a `.zip` or `.tar.gz` archive into `destination`, refusing any
/// entry that would land outside it.
pub(crate) async fn extract(archive: PathBuf, destination: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&destination)?;
        let name = archive
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        // A VOICEVOX package is a zip under its own name.
        if name.ends_with(".zip") || name.ends_with(".vvpp") {
            extract_zip(&archive, &destination)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            extract_tar(&archive, &destination)
        } else {
            bail!("unsupported archive format")
        }
    })
    .await
    .context("extraction task failed")?
}

/// Joins the numbered parts of one archive, in order, into `into`.
pub(crate) async fn join(parts: &[PathBuf], into: &Path) -> Result<()> {
    let mut joined = tokio::fs::File::create(into).await?;
    for part in parts {
        let mut part = tokio::fs::File::open(part).await?;
        tokio::io::copy(&mut part, &mut joined).await?;
    }
    tokio::io::AsyncWriteExt::flush(&mut joined).await?;
    Ok(())
}

fn contained(relative: &Path) -> bool {
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    unzip(
        std::fs::File::open(archive)?,
        destination,
        usize::MAX,
        u64::MAX,
    )
}

/// Unpacks a zip into `destination`, refusing entries that leave it, links,
/// and archives with more than `files` entries or `bytes` unpacked.
pub(crate) fn unzip(
    archive: impl std::io::Read + std::io::Seek,
    destination: &Path,
    files: usize,
    bytes: u64,
) -> Result<()> {
    let mut zip = zip::ZipArchive::new(archive)?;
    anyhow::ensure!(zip.len() <= files, "the archive holds too many files");
    let mut budget = bytes;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        anyhow::ensure!(!entry.is_symlink(), "the archive holds a link");
        let relative = entry
            .enclosed_name()
            .filter(|path| contained(path))
            .context("archive entry escapes its folder")?;
        let path = destination.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&path)?;
        let mut limited = std::io::Read::take(&mut entry, budget.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut file)?;
        budget = budget
            .checked_sub(written)
            .context("the archive unpacks too large")?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o755))?;
        }
    }
    Ok(())
}

fn extract_tar(archive: &Path, destination: &Path) -> Result<()> {
    let decoder = flate2::read::GzDecoder::new(std::fs::File::open(archive)?);
    let mut tar = tar::Archive::new(decoder);
    tar.set_preserve_permissions(false);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let relative = entry.path()?.into_owned();
        ensure!(contained(&relative), "archive entry escapes its folder");
        let kind = entry.header().entry_type();
        ensure!(
            !(kind.is_symlink() || kind.is_hard_link())
                || entry
                    .link_name()?
                    .is_some_and(|target| contained(&target) && target.components().count() == 1),
            "archive link escapes its folder"
        );
        // `unpack_in` refuses anything that would resolve outside the folder.
        ensure!(
            entry.unpack_in(destination)?,
            "archive entry escapes its folder"
        );
    }
    Ok(())
}

/// Finds `engine`'s server below `root`: its own executable, or the combined
/// one that serves through a subcommand.
pub(crate) fn find_server(root: &Path, engine: super::catalog::Engine) -> Option<PathBuf> {
    find_executable(root, engine.server()).or_else(|| {
        engine
            .combined()
            .and_then(|(stem, _)| find_executable(root, stem))
    })
}

/// Finds `stem` (plus the platform's executable suffix) anywhere below `root`.
pub(crate) fn find_executable(root: &Path, stem: &str) -> Option<PathBuf> {
    let wanted = format!("{stem}{}", std::env::consts::EXE_SUFFIX);
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name().to_string_lossy() == wanted {
                return Some(entry.path());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[tokio::test]
    async fn split_parts_join_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let parts = [dir.path().join("a.001"), dir.path().join("a.002")];
        std::fs::write(&parts[0], b"voice")?;
        std::fs::write(&parts[1], b"vox")?;
        let joined = dir.path().join("a.vvpp");
        join(&parts, &joined).await?;
        assert_eq!(std::fs::read(joined)?, b"voicevox");
        Ok(())
    }

    #[test]
    fn traversal_is_refused() {
        assert!(contained(Path::new("build/bin/llama-server")));
        assert!(!contained(Path::new("../evil")));
        assert!(!contained(Path::new("/etc/passwd")));
    }

    #[tokio::test]
    async fn zip_archives_extract_and_executables_are_found() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("server.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive)?);
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            zip.start_file(
                format!("build/bin/llama-server{}", std::env::consts::EXE_SUFFIX),
                options,
            )?;
            zip.write_all(b"binary")?;
            zip.finish()?;
        }
        let out = dir.path().join("out");
        extract(archive, out.clone()).await?;
        let found = find_executable(&out, "llama-server").expect("server found");
        assert_eq!(std::fs::read(found)?, b"binary");
        Ok(())
    }

    #[tokio::test]
    async fn a_file_is_verified_by_its_digest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("model.gguf");
        std::fs::write(&path, b"weights")?;
        let digest = hex::encode(Sha256::digest(b"weights"));
        assert!(verify(&path, &digest).await?);
        assert!(!verify(&path, &"0".repeat(64)).await?);
        assert!(!verify(&dir.path().join("missing"), &digest).await?);
        Ok(())
    }
}
