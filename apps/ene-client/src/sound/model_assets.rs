//! The pinned ONNX voice models and their automatic download.
//!
//! The client ships without the Silero VAD and Smart Turn models; instead it
//! downloads two exact, pinned copies on first launch and verifies every byte
//! before an engine is ever allowed to score audio. A model already on disk is
//! re-verified by size and SHA-256, so a truncated or corrupted download heals
//! itself on the next start.

use super::smart_turn::{SmartTurnV3, TurnDetector};
use super::vad_engine::{SileroVadV6, VadDetector};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// The engine label the diagnostics show once both models are live.
pub(crate) const ENGINE_LABEL: &str = "Silero VAD v6.2 + Smart Turn v3.2";
/// The engine label shown while the models are still being fetched.
pub(crate) const PREPARING_LABEL: &str = "モデル準備中...（Earshot VAD）";
/// The engine label shown when the models could not be fetched.
pub(crate) const OFFLINE_LABEL: &str = "Earshot VAD（モデル未取得）";

/// One pinned model: where it comes from and exactly what it must be.
struct ModelSpec {
    name: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
}

const SILERO_VAD: ModelSpec = ModelSpec {
    name: "silero_vad.onnx",
    url: "https://raw.githubusercontent.com/snakers4/silero-vad/be95df9152c0d7618fa1edfeb296fc3dae32376f/src/silero_vad/data/silero_vad.onnx",
    size: 2_327_524,
    sha256: "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3",
};

const SMART_TURN: ModelSpec = ModelSpec {
    name: "smart-turn-v3.2-cpu.onnx",
    url: "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx",
    size: 8_679_182,
    sha256: "2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f",
};

/// How many bytes one verification pass reads at a time.
const READ_CHUNK: usize = 64 * 1024;

/// Where each pinned model lives once it is on disk.
#[derive(Debug, Clone)]
pub(crate) struct VoiceModelPaths {
    pub(crate) silero_vad: PathBuf,
    pub(crate) smart_turn: PathBuf,
}

/// Both live engines, ready for the capture worker to install.
pub(crate) struct LoadedVoiceModels {
    pub(crate) vad: Box<dyn VadDetector>,
    pub(crate) turn: Box<dyn TurnDetector>,
    /// The status the diagnostics report once this is installed.
    pub(crate) label: String,
}

/// The hot-swap slot the background loader fills and the capture worker drains.
pub(crate) type VoiceModelSlot = Arc<parking_lot::Mutex<Option<LoadedVoiceModels>>>;

/// The wiring shared by the background loader and the capture worker: the
/// hot-swap slot plus the flag that says something is waiting inside it.
#[derive(Clone)]
pub(crate) struct VoiceModelWiring {
    /// The slot the background loader fills with the verified engines.
    pub(crate) slot: VoiceModelSlot,
    /// Set once the slot has been filled with the loaded engines.
    pub(crate) ready: super::Signal,
}

/// A fresh, empty hot-swap wiring: an empty slot and its "loaded" flag.
pub(crate) fn voice_model_wiring() -> VoiceModelWiring {
    VoiceModelWiring {
        slot: Arc::new(parking_lot::Mutex::new(None)),
        ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    }
}

/// Makes sure both pinned models are on disk, downloading any missing one.
///
/// A model that is already present and verifies is reused immediately; a
/// missing or corrupt one is streamed to `<name>.partial`, verified by exact
/// size and SHA-256, and only then renamed into place.
pub(crate) async fn ensure_voice_models(models_dir: PathBuf) -> Result<VoiceModelPaths> {
    tokio::fs::create_dir_all(&models_dir)
        .await
        .with_context(|| format!("model dir {} is not writable", models_dir.display()))?;
    let client = reqwest::Client::new();
    fetch(&SILERO_VAD, &models_dir, &client).await?;
    fetch(&SMART_TURN, &models_dir, &client).await?;
    Ok(VoiceModelPaths {
        silero_vad: models_dir.join(SILERO_VAD.name),
        smart_turn: models_dir.join(SMART_TURN.name),
    })
}

/// Downloads and verifies one pinned model, reusing a healthy on-disk copy.
async fn fetch(spec: &ModelSpec, models_dir: &Path, client: &reqwest::Client) -> Result<()> {
    let path = models_dir.join(spec.name);
    if file_matches(&path, spec.size, spec.sha256) {
        return Ok(());
    }
    let partial = models_dir.join(format!("{}.partial", spec.name));
    let downloaded = stream_to(&partial, spec, client).await;
    if let Err(error) = downloaded {
        // A half-written partial is never a model: the next attempt starts over.
        let _removed = tokio::fs::remove_file(&partial).await;
        return Err(error);
    }
    let mut digest = DownloadDigest::new();
    digest.absorb_file(&partial)?;
    publish(&partial, &path, digest, spec.size, spec.sha256)
}

/// Streams one model to `partial`, hashing every chunk as it lands.
async fn stream_to(partial: &Path, spec: &ModelSpec, client: &reqwest::Client) -> Result<()> {
    let response = client
        .get(spec.url)
        .send()
        .await
        .with_context(|| format!("{} could not be fetched", spec.name))?
        .error_for_status()
        .with_context(|| format!("{} was refused", spec.name))?;
    let mut file = tokio::fs::File::create(partial)
        .await
        .with_context(|| format!("{} could not be written", partial.display()))?;
    let mut digest = DownloadDigest::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("{} stopped mid-download", spec.name))?
    {
        digest.update(&chunk);
        file.write_all(&chunk)
            .await
            .with_context(|| format!("{} could not be written", partial.display()))?;
    }
    file.flush().await?;
    Ok(())
}

/// Verifies the finished download and renames it into place, atomically.
///
/// A mismatch is an error, and the `.partial` file never survives it.
pub(crate) fn publish(
    partial: &Path,
    path: &Path,
    digest: DownloadDigest,
    size: u64,
    sha256: &str,
) -> Result<()> {
    if !digest.matches(size, sha256) {
        let _removed = std::fs::remove_file(partial);
        bail!("the downloaded model failed verification");
    }
    std::fs::rename(partial, path)
        .with_context(|| format!("{} could not be published", path.display()))
}

/// The SHA-256 of a finished download, built while it streamed in.
#[derive(Debug)]
pub(crate) struct DownloadDigest {
    hasher: Sha256,
    len: u64,
}

impl DownloadDigest {
    pub(crate) fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            len: 0,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.len += bytes.len() as u64;
    }

    /// Hashes a finished file in chunks, for verification on disk.
    pub(crate) fn absorb_file(&mut self, path: &Path) -> Result<()> {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("{} is unreadable", path.display()))?;
        let mut buffer = vec![0_u8; READ_CHUNK];
        loop {
            let read = file
                .read(&mut buffer)
                .with_context(|| format!("{} is unreadable", path.display()))?;
            if read == 0 {
                return Ok(());
            }
            self.update(&buffer[..read]);
        }
    }

    /// Whether the hashed bytes are exactly the expected model.
    pub(crate) fn matches(self, size: u64, sha256: &str) -> bool {
        self.len == size && hex::encode(self.hasher.finalize()) == sha256
    }
}

/// Whether the file on disk is exactly the expected model.
fn file_matches(path: &Path, size: u64, sha256: &str) -> bool {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() != size) {
        return false;
    }
    let mut digest = DownloadDigest::new();
    digest.absorb_file(path).is_ok() && digest.matches(size, sha256)
}

/// Loads both verified models into engines the capture worker can install.
pub(crate) fn load_voice_models(paths: &VoiceModelPaths) -> Result<LoadedVoiceModels> {
    let vad = SileroVadV6::load(&paths.silero_vad)?;
    let turn = SmartTurnV3::load(&paths.smart_turn)?;
    tracing::info!(engine = ENGINE_LABEL, "voice models ready");
    Ok(LoadedVoiceModels {
        vad: Box::new(vad),
        turn: Box::new(turn),
        label: ENGINE_LABEL.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected size and SHA-256 of some fixture bytes.
    fn expectation(bytes: &[u8]) -> (u64, String) {
        let mut digest = DownloadDigest::new();
        digest.update(bytes);
        let sha = hex::encode(digest.hasher.clone().finalize());
        (bytes.len() as u64, sha)
    }

    #[test]
    fn a_matching_file_verifies() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model.onnx");
        let bytes = b"an exact onnx payload".to_vec();
        std::fs::write(&path, &bytes).expect("written");
        let (size, sha) = expectation(&bytes);
        assert!(file_matches(&path, size, &sha));
    }

    #[test]
    fn a_corrupted_file_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model.onnx");
        let bytes = b"an exact onnx payload".to_vec();
        std::fs::write(&path, &bytes).expect("written");
        let (size, sha) = expectation(&bytes);
        let mut corrupted = bytes.clone();
        corrupted[0] = b'A';
        std::fs::write(&path, &corrupted).expect("written");
        assert!(!file_matches(&path, size, &sha));
        // The same bytes under a wrong expected size fail too, even when the
        // hash alone would match.
        let (_, only_sha) = expectation(&corrupted);
        assert!(file_matches(&path, corrupted.len() as u64, &only_sha));
        assert!(!file_matches(&path, corrupted.len() as u64 + 1, &only_sha));
    }

    #[test]
    fn a_wrong_size_is_rejected_before_hashing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("model.onnx");
        std::fs::write(&path, b"short").expect("written");
        assert!(!file_matches(&path, 100, "0000"));
        assert!(!file_matches(&dir.path().join("missing.onnx"), 0, ""));
    }

    #[test]
    fn a_verified_partial_is_published_atomically() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bytes = b"an exact onnx payload".to_vec();
        let (size, sha) = expectation(&bytes);
        let partial = dir.path().join("model.onnx.partial");
        let path = dir.path().join("model.onnx");
        let mut digest = DownloadDigest::new();
        digest.update(&bytes);
        std::fs::write(&partial, &bytes).expect("written");
        publish(&partial, &path, digest, size, &sha).expect("published");
        assert!(path.is_file(), "the finished model is in place");
        assert!(!partial.exists(), "the partial is gone");
        assert_eq!(std::fs::read(&path).expect("read"), bytes);
    }

    #[test]
    fn a_mismatched_partial_is_removed_and_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bytes = b"an exact onnx payload".to_vec();
        let (size, sha) = expectation(&bytes);
        for (name, written, expected) in [
            (
                "wrong bytes",
                b"not the payload at all".to_vec(),
                (size, sha.clone()),
            ),
            ("wrong size", bytes.clone(), (size + 1, sha.clone())),
        ] {
            let partial = dir.path().join(format!("{name}.onnx.partial"));
            let path = dir.path().join(format!("{name}.onnx"));
            let mut digest = DownloadDigest::new();
            digest.update(&written);
            std::fs::write(&partial, &written).expect("written");
            let published = publish(&partial, &path, digest, expected.0, &expected.1);
            assert!(published.is_err(), "{name} must not be published");
            assert!(!partial.exists(), "{name} leaves no partial behind");
            assert!(!path.exists(), "{name} never becomes a model");
        }
    }

    #[tokio::test]
    async fn a_failed_download_leaves_no_partial_behind() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A port nothing listens on: the fetch fails before any byte lands.
        let spec = ModelSpec {
            name: "missing.onnx",
            url: "http://127.0.0.1:1/nothing",
            size: 1,
            sha256: "00",
        };
        let client = reqwest::Client::new();
        let fetched = fetch(&spec, dir.path(), &client).await;
        assert!(fetched.is_err(), "an unreachable model must fail");
        assert!(
            std::fs::read_dir(dir.path()).expect("temp dir").count() == 0,
            "a failed download leaves no partial behind"
        );
    }
}
