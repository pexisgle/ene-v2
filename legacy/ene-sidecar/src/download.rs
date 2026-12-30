//! Files from the web, each pinned by its size and SHA-256.
//!
//! A file or folder takes its name only once it is complete and exactly what it
//! was pinned to be, so whatever has a name is whole. What a download got so far
//! waits beside it under the name with `.part` added, and the next one goes on
//! from there. Dropping a future stops its download.

use crate::staged;
use anyhow::{Context as _, Result, ensure};
use reqwest::{StatusCode, header::RANGE};
use serde::{Deserialize, Deserializer, de::Error as _};
use sha2::{Digest as _, Sha256};
use std::{
    borrow::Cow,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

/// A file on the web, and exactly what it must be.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pinned {
    /// Its last part is what the file is called.
    pub url: Cow<'static, str>,
    pub size: u64,
    /// Lowercase hex.
    #[serde(deserialize_with = "digest")]
    pub sha256: Cow<'static, str>,
}

fn digest<'de, D: Deserializer<'de>>(input: D) -> Result<Cow<'static, str>, D::Error> {
    let text = String::deserialize(input)?.to_ascii_lowercase();
    let bytes = hex::decode(&text).unwrap_or_default();
    if bytes.len() != Sha256::output_size() {
        return Err(D::Error::custom("a SHA-256 is 64 hexadecimal digits"));
    }
    Ok(text.into())
}

/// Why a download failed, where knowing helps the person who asked for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server did not answer, refused, or stopped answering.
    Unreachable,
    /// What it served is not the pinned file.
    Mismatch,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreachable => "the download could not be reached",
            Self::Mismatch => "the download is not the file it was pinned to be",
        })
    }
}

impl std::error::Error for Failure {}

impl Pinned {
    /// Puts the file into `dir` under its own name and returns where it is,
    /// telling `progress` how many bytes are there.
    pub async fn fetch(&self, dir: &Path, progress: impl Fn(u64)) -> Result<PathBuf> {
        let path = dir.join(self.name()?);
        if tokio::fs::try_exists(&path).await? {
            progress(self.size);
            return Ok(path);
        }
        tokio::fs::create_dir_all(dir).await?;
        let part = part(&path);
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&part)
            .await?;
        let mut hash = Sha256::new();
        let mut done = 0;
        let mut buffer = vec![0; 1 << 20];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            done += read as u64;
        }
        if done < self.size {
            let mut response = self.request(done).await.context(Failure::Unreachable)?;
            if response.status() != StatusCode::PARTIAL_CONTENT {
                // The server starts over, and so does the file.
                file.set_len(0).await?;
                file.rewind().await?;
                hash = Sha256::new();
                done = 0;
            }
            while done <= self.size
                && let Some(chunk) = response.chunk().await.context(Failure::Unreachable)?
            {
                file.write_all(&chunk).await?;
                hash.update(&chunk);
                done += chunk.len() as u64;
                progress(done);
            }
            file.sync_all().await?;
        }
        drop(file);
        if done != self.size || hex::encode(hash.finalize()) != self.sha256 {
            tokio::fs::remove_file(&part).await?;
            return Err(Failure::Mismatch.into());
        }
        tokio::fs::rename(&part, &path).await?;
        Ok(path)
    }

    /// Asks for the file from its byte `start` on.
    async fn request(&self, start: u64) -> reqwest::Result<reqwest::Response> {
        reqwest::Client::builder()
            .user_agent("ene")
            // A large file may take long, so only the waits are bounded.
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?
            .get(&*self.url)
            .header(RANGE, format!("bytes={start}-"))
            .send()
            .await?
            .error_for_status()
    }

    /// What the file is called.
    pub fn name(&self) -> Result<&str> {
        let path = self.url.split(['?', '#']).next().unwrap_or_default();
        let name = path.rsplit('/').next().unwrap_or_default();
        ensure!(
            Path::new(name).file_name() == Some(OsStr::new(name)),
            "the download's URL names no file"
        );
        Ok(name)
    }
}

/// Puts what `files` hold into the folder `dir`: archives unpacked, and anything
/// else as it is, ready to run. `progress` hears how many bytes of them all are
/// there. A folder that exists already is complete.
pub async fn install(files: &[Pinned], dir: &Path, progress: impl Fn(u64)) -> Result<()> {
    if tokio::fs::try_exists(dir).await? {
        return Ok(());
    }
    let staging = part(dir);
    let mut fetched = Vec::new();
    let mut before = 0;
    for file in files {
        let done = |done| progress(before + done);
        fetched.push(file.fetch(&staging, done).await?);
        before += file.size;
    }
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let content = fresh(staging.join("content"))?;
        for file in joined(fetched, &staging)? {
            let unpacked = fresh(staging.join("unpacked"))?;
            unpack(&file, &unpacked)?;
            for entry in std::fs::read_dir(unwrapped(unpacked)?)? {
                let entry = entry?;
                std::fs::rename(entry.path(), content.join(entry.file_name()))?;
            }
        }
        std::fs::rename(content, &dir)?;
        std::fs::remove_dir_all(&staging)?;
        Ok(())
    })
    .await
    .context("the unpacking stopped")?
}

/// Deletes everything beside `dir`: the versions it replaces, and what is left of
/// downloads that never became one.
pub async fn keep_only(dir: &Path) -> Result<()> {
    let beside = std::fs::read_dir(dir.parent().unwrap_or(dir))?;
    let beside: Vec<_> = beside.collect::<std::io::Result<_>>()?;
    for other in beside.iter().map(std::fs::DirEntry::path) {
        if other != dir {
            staged::remove(other).await?;
        }
    }
    Ok(())
}

/// Where what is not complete yet waits to be called `path`.
fn part(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    name.into()
}

/// The empty folder `dir`, whatever an unpacking that was cut short left there.
fn fresh(dir: PathBuf) -> Result<PathBuf> {
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The files with an archive that came in numbered parts put together again.
fn joined(files: Vec<PathBuf>, staging: &Path) -> Result<Vec<PathBuf>> {
    let is_part = |file: &PathBuf| file.extension() == Some(OsStr::new("vvppp"));
    let (parts, mut files): (Vec<_>, Vec<_>) = files.into_iter().partition(is_part);
    if !parts.is_empty() {
        let path = staging.join("joined.zip");
        let mut whole = std::fs::File::create(&path)?;
        for part in parts {
            std::io::copy(&mut std::fs::File::open(part)?, &mut whole)?;
        }
        files.push(path);
    }
    Ok(files)
}

/// Unpacks `file` into `dir`, or moves it there when it is no archive.
fn unpack(file: &Path, dir: &Path) -> Result<()> {
    let name = file.file_name().unwrap_or_default();
    let ends = |suffixes: &[&str]| {
        let name = name.to_string_lossy();
        suffixes.iter().any(|suffix| name.ends_with(suffix))
    };
    if ends(&[".zip", ".vvpp"]) {
        zip::ZipArchive::new(std::fs::File::open(file)?)?.extract(dir)?;
    } else if ends(&[".tar.gz", ".tgz"]) {
        let bytes = flate2::read::GzDecoder::new(std::fs::File::open(file)?);
        tar::Archive::new(bytes).unpack(dir)?;
    } else {
        let program = dir.join(name);
        std::fs::rename(file, &program)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

/// The folder that holds what an archive does: most hold a single one, called
/// after the archive.
fn unwrapped(unpacked: PathBuf) -> Result<PathBuf> {
    let mut entries = std::fs::read_dir(&unpacked)?;
    match (entries.next().transpose()?, entries.next()) {
        (Some(only), None) if only.file_type()?.is_dir() => Ok(only.path()),
        _ => Ok(unpacked),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io::Write as _};
    use tokio::net::TcpListener;

    /// How a server treats a request.
    #[derive(Clone, Copy)]
    enum Answer {
        /// It sends the bytes asked for.
        Range,
        /// It sends the file from its start, whatever was asked for.
        Whole,
        /// It goes away after this many bytes.
        Cut(usize),
    }

    /// Serves `body` as `name`.
    async fn serve(body: Vec<u8>, name: &str, answer: Answer) -> Result<Pinned> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/{name}?x=1", listener.local_addr()?);
        let pinned = Pinned {
            url: url.into(),
            size: body.len() as u64,
            sha256: hex::encode(Sha256::digest(&body)).into(),
        };
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_ascii_lowercase();
                let asked = request
                    .split_once("bytes=")
                    .and_then(|(_, rest)| rest.split('-').next()?.parse().ok())
                    .unwrap_or(0);
                let (status, rest) = match answer {
                    Answer::Whole => ("200 OK", &body[..]),
                    _ => ("206 Partial Content", &body[asked..]),
                };
                let length = rest.len();
                let head = format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\n\r\n");
                let most = match answer {
                    Answer::Cut(most) => most.min(length),
                    _ => length,
                };
                drop(stream.write_all(head.as_bytes()).await);
                drop(stream.write_all(&rest[..most]).await);
            }
        });
        Ok(pinned)
    }

    #[tokio::test]
    async fn a_download_goes_on_from_where_the_last_one_stopped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let seen = Cell::new(0);
        let path = dir.path().join("model.bin");
        for goes_on in [Answer::Cut(5), Answer::Whole] {
            let file = serve(b"voicevox".to_vec(), "model.bin", Answer::Cut(5)).await?;
            let stopped = file.fetch(dir.path(), |done| seen.set(done)).await;
            let why = stopped.expect_err("the connection dropped");
            assert_eq!(why.downcast_ref(), Some(&Failure::Unreachable));
            assert!(seen.get() <= 5 && !path.exists());
            let file = serve(b"voicevox".to_vec(), "model.bin", goes_on).await?;
            file.fetch(dir.path(), |done| seen.set(done)).await?;
            assert_eq!(
                (std::fs::read(&path)?, seen.get()),
                (b"voicevox".to_vec(), 8)
            );
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn anything_but_the_pinned_file_is_thrown_away() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let right = serve(b"weights".to_vec(), "model.bin", Answer::Range).await?;
        let mut other_bytes = right.clone();
        other_bytes.sha256 = "0".repeat(64).into();
        let mut longer = right.clone();
        longer.size = 3;
        for wrong in [other_bytes, longer] {
            let refused = wrong.fetch(dir.path(), |_| {}).await;
            let why = refused.expect_err("not the pinned file");
            assert_eq!(why.downcast_ref(), Some(&Failure::Mismatch));
            assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        }
        right.fetch(dir.path(), |_| {}).await?;
        let nameless = Pinned {
            url: "https://example.com/a/..".into(),
            ..right
        };
        assert!(nameless.fetch(dir.path(), |_| {}).await.is_err());
        Ok(())
    }

    /// A zip that holds one file at `path`.
    fn archive(path: &str) -> Result<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(path, zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"binary")?;
        Ok(zip.finish()?.into_inner())
    }

    #[tokio::test]
    async fn a_folder_appears_once_everything_in_it_is_there() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("1.0");
        // Each archive packs its files in a folder of its own, and they are to
        // lie next to each other.
        let server = archive("release/bin/server")?;
        let library = archive("release-libraries/library")?;
        let archives = [
            serve(server, "server.zip", Answer::Range).await?,
            serve(library, "library.zip", Answer::Range).await?,
        ];
        install(&archives, &dir, |_| {}).await?;
        assert_eq!(std::fs::read(dir.join("bin/server"))?, b"binary");
        assert_eq!(std::fs::read(dir.join("library"))?, b"binary");
        assert_eq!(std::fs::read_dir(root.path())?.count(), 1);
        // What it replaces goes with one word.
        std::fs::create_dir_all(root.path().join("0.9/bin"))?;
        keep_only(&dir).await?;
        assert_eq!(std::fs::read_dir(root.path())?.count(), 1);
        // It is complete, so nothing is asked for again.
        let gone = Pinned {
            url: "http://127.0.0.1:1/server.zip".into(),
            size: 1,
            sha256: "".into(),
        };
        install(&[gone], &dir, |_| {}).await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_archive_in_parts_and_a_plain_program_install_too() -> Result<()> {
        let root = tempfile::tempdir()?;
        let whole = archive("release/bin/server")?;
        let (first, second) = whole.split_at(40);
        let parts = [
            serve(first.to_vec(), "voice.001.vvppp", Answer::Range).await?,
            serve(second.to_vec(), "voice.002.vvppp", Answer::Range).await?,
        ];
        let voice = root.path().join("voice");
        install(&parts, &voice, |_| {}).await?;
        assert_eq!(std::fs::read(voice.join("bin/server"))?, b"binary");
        let tool = serve(b"program".to_vec(), "tool.exe", Answer::Range).await?;
        let dir = root.path().join("tool");
        install(&[tool], &dir, |_| {}).await?;
        assert_eq!(std::fs::read(dir.join("tool.exe"))?, b"program");
        Ok(())
    }
}
