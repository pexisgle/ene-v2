//! The short-lived binary store and the content-addressed avatar store.
//!
//! A `blob_id` is the only way a binary travels between a client and the host:
//! the Control WS stays pure JSON (`docs/api.md` section 1). A blob is one
//! owner-only file under `<state_dir>/blobs` beside its metadata, kept under a
//! total-size bound and a fifteen-minute TTL, and never written to the
//! conversation log. A blob a companion's dialogue still names is kept past that
//! TTL, until no history replays it any more. Avatars persist, named by the
//! SHA-256 of their bytes, so a companion's model is fetched once and verified
//! forever.

use super::auth::AuthPrincipal;
use super::error::{ApiError, ApiResult};
use ene_domain::id::{BlobId, ClientId, CompanionId};
use ene_host_kernel::BlobKeeper;
use ene_plugin_abi::host::{BlobData, BlobReader, BoxFuture, Bytes};
use ene_protocol::http::BlobUploadResponse;
use jiff::Timestamp;
use parking_lot::Mutex;
use private_fs::PrivateDir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The largest single blob the host accepts: 16 MiB.
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// The most this host keeps in blobs at once: 64 MiB.
pub const MAX_BLOB_TOTAL: usize = 64 * 1024 * 1024;
/// How long an unreferenced blob is kept: fifteen minutes.
pub const BLOB_TTL: Duration = Duration::from_secs(15 * 60);
/// The largest avatar the host accepts: 64 MiB.
pub const MAX_AVATAR_BYTES: usize = 64 * 1024 * 1024;
/// The default media type of an uploaded blob.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// One blob as `<blob_id>.json` holds it: everything but the bytes themselves.
///
/// A file written by an earlier version may carry a `readable_by` set; serde
/// ignores it, because nothing ever filled it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Blob {
    content_type: String,
    owner: ClientId,
    expires_at_unix_secs: i64,
    /// The size of the file on disk, measured when this store opened it.
    #[serde(skip)]
    bytes: usize,
}

/// A bounded, short-lived blob store over `<state_dir>/blobs`.
#[derive(Debug)]
pub struct BlobStore {
    dir: PathBuf,
    inner: Mutex<Inner>,
    capacity: usize,
    ttl: Duration,
}

/// What the store holds, and the order to drop it in.
#[derive(Debug, Default)]
struct Inner {
    blobs: BTreeMap<BlobId, Blob>,
    /// Every blob, oldest first.
    order: VecDeque<BlobId>,
    total: usize,
    /// The blobs each companion's dialogue still names, replaced as a whole.
    kept: BTreeMap<CompanionId, BTreeSet<BlobId>>,
}

impl BlobStore {
    /// The store under `dir`, holding the documented bounds.
    pub fn open(dir: impl Into<PathBuf>) -> ApiResult<Self> {
        Self::open_with(dir.into(), MAX_BLOB_TOTAL, BLOB_TTL)
    }

    /// The same store with explicit bounds, so a test can see them without
    /// filling a disk.
    fn open_with(dir: PathBuf, capacity: usize, ttl: Duration) -> ApiResult<Self> {
        PrivateDir::ensure(&dir).map_err(|error| {
            ApiError::internal(format!("the blob folder is not writable: {error}"))
        })?;
        let mut inner = Inner::default();
        let mut loaded: Vec<(i64, BlobId, Blob)> = Vec::new();
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let blob_id = BlobId::from(stem);
            // A blob whose file is gone is not one this host still holds.
            let Ok(size) = std::fs::metadata(dir.join(format!("{stem}.bin"))) else {
                continue;
            };
            let Ok(text) = std::fs::read(&path) else {
                continue;
            };
            let Ok(mut blob) = serde_json::from_slice::<Blob>(&text) else {
                continue;
            };
            blob.bytes = usize::try_from(size.len()).unwrap_or_default();
            loaded.push((blob.expires_at_unix_secs, blob_id, blob));
        }
        // Oldest first, so the eviction order survives the restart.
        loaded.sort_by_key(|(expires_at, _, _)| *expires_at);
        for (_, blob_id, blob) in loaded {
            inner.total += blob.bytes;
            inner.order.push_back(blob_id.clone());
            inner.blobs.insert(blob_id, blob);
        }
        Ok(Self {
            dir,
            inner: Mutex::new(inner),
            capacity,
            ttl,
        })
    }

    /// Stores one upload and answers the id it got.
    pub fn put(
        &self,
        bytes: &[u8],
        content_type: &str,
        owner: &ClientId,
    ) -> ApiResult<BlobUploadResponse> {
        if bytes.is_empty() {
            return Err(ApiError::invalid("body", "an upload must carry bytes"));
        }
        if bytes.len() > MAX_BLOB_BYTES {
            return Err(ApiError::invalid(
                "body",
                format!("a blob may be at most {MAX_BLOB_BYTES} bytes"),
            ));
        }
        let now = Timestamp::now();
        let seconds = i64::try_from(self.ttl.as_secs()).unwrap_or(900);
        let expires = Timestamp::from_second(now.as_second() + seconds).unwrap_or(now);
        let blob_id = BlobId::new_uuid();
        let blob = Blob {
            content_type: normalised_type(content_type),
            owner: owner.clone(),
            expires_at_unix_secs: expires.as_second(),
            bytes: bytes.len(),
        };
        // Both files are durable before the id that names them is answered.
        self.write(&blob_id, bytes, &blob)?;
        let mut inner = self.inner.lock();
        let mut removed = evict_expired(&mut inner);
        // Room is made before the upload is added: what the person sends now is
        // never the one to go, even when the conversation keeps all the rest.
        while inner.total + bytes.len() > self.capacity {
            let Some(victim) = drop_one(&mut inner) else {
                break;
            };
            removed.push(victim);
        }
        inner.total += bytes.len();
        inner.order.push_back(blob_id.clone());
        inner.blobs.insert(blob_id.clone(), blob);
        drop(inner);
        self.remove_files(&removed);
        Ok(BlobUploadResponse {
            blob_id,
            expires_at: expires.to_string(),
        })
    }

    /// One blob's bytes and media type.
    ///
    /// A `presence` device may read any live blob; a `node` device only the
    /// blobs it uploaded itself.
    pub fn get(&self, blob_id: &BlobId, principal: &AuthPrincipal) -> ApiResult<(Vec<u8>, String)> {
        let blob = self.readable(blob_id, principal)?;
        let bytes = self.bytes(blob_id).ok_or_else(|| gone(blob_id))?;
        Ok((bytes, blob.content_type))
    }

    /// Checks that this device may send every one of `blob_ids`, without
    /// reading a byte: a message names what it carries, and the kernel reads it
    /// when the model is called.
    pub fn check_readable(&self, blob_ids: &[BlobId], principal: &AuthPrincipal) -> ApiResult<()> {
        for blob_id in blob_ids {
            self.readable(blob_id, principal)?;
        }
        Ok(())
    }

    /// One live blob's bytes and media type, whoever asks for it.
    ///
    /// This is the read the kernel makes through
    /// [`BlobReader`](ene_plugin_abi::host::BlobReader): it runs in this process
    /// with the person's own authority, so the per-device rule of
    /// [`BlobStore::get`] is not applied to it. A blob that expired, that this
    /// host never held, or whose file cannot be read answers `None`.
    pub fn read(&self, blob_id: &BlobId) -> Option<BlobData> {
        let blob = self.live(blob_id).ok()?;
        Some(BlobData {
            bytes: Bytes::from(self.bytes(blob_id)?),
            media_type: blob.content_type,
        })
    }

    /// Replaces the blobs one companion's dialogue keeps alive: a kept blob does
    /// not expire by its TTL, and one that stops being kept goes as soon as its
    /// TTL has passed.
    pub fn keep(&self, companion_id: &CompanionId, blob_ids: BTreeSet<BlobId>) {
        let mut inner = self.inner.lock();
        if blob_ids.is_empty() {
            inner.kept.remove(companion_id);
        } else {
            inner.kept.insert(companion_id.clone(), blob_ids);
        }
        let removed = evict_expired(&mut inner);
        drop(inner);
        self.remove_files(&removed);
    }

    /// One live blob this device may read.
    fn readable(&self, blob_id: &BlobId, principal: &AuthPrincipal) -> ApiResult<Blob> {
        let blob = self.live(blob_id)?;
        if principal.is_presence() || blob.owner == principal.client_id {
            Ok(blob)
        } else {
            Err(ApiError::forbidden(format!(
                "blob {blob_id} was not opened to {}",
                principal.client_id
            )))
        }
    }

    /// One blob this store still holds, after dropping what has expired.
    fn live(&self, blob_id: &BlobId) -> ApiResult<Blob> {
        let mut inner = self.inner.lock();
        let removed = evict_expired(&mut inner);
        let found = inner.blobs.get(blob_id).cloned();
        drop(inner);
        self.remove_files(&removed);
        found.ok_or_else(|| gone(blob_id))
    }

    /// The bytes of one blob's file, or `None` when they cannot be read.
    fn bytes(&self, blob_id: &BlobId) -> Option<Vec<u8>> {
        Self::bytes_in(&self.dir, blob_id)
    }

    fn bytes_in(dir: &Path, blob_id: &BlobId) -> Option<Vec<u8>> {
        let mut file = PrivateDir::open(dir)
            .ok()?
            .open_file(format!("{blob_id}.bin"))
            .ok()?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).ok()?;
        Some(bytes)
    }

    /// Writes one blob's bytes and then its metadata.
    fn write(&self, blob_id: &BlobId, bytes: &[u8], blob: &Blob) -> ApiResult<()> {
        let directory = PrivateDir::ensure(&self.dir).map_err(|error| {
            ApiError::internal(format!("the blob folder is not writable: {error}"))
        })?;
        let meta = serde_json::to_vec(blob)
            .map_err(|error| ApiError::internal(format!("blob metadata failed: {error}")))?;
        directory
            .write_atomic_durable(format!("{blob_id}.bin"), bytes)
            .map_err(|error| ApiError::internal(format!("the blob was not saved: {error}")))?;
        directory
            .write_atomic_durable(format!("{blob_id}.json"), &meta)
            .map_err(|error| ApiError::internal(format!("blob metadata was not saved: {error}")))
    }

    /// Removes the files of the blobs the bookkeeping already dropped.
    fn remove_files(&self, blob_ids: &[BlobId]) {
        let Ok(directory) = PrivateDir::open(&self.dir) else {
            return;
        };
        for blob_id in blob_ids {
            let _bin =
                directory.remove_file(format!("{blob_id}.bin"), private_fs::Durability::None);
            let _meta =
                directory.remove_file(format!("{blob_id}.json"), private_fs::Durability::None);
        }
    }
}

impl BlobReader for BlobStore {
    fn read_blob<'a>(&'a self, blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        Box::pin(async move {
            self.read(blob_id)
                .ok_or_else(|| anyhow::anyhow!("blob {blob_id} not found or expired"))
        })
    }
}

impl BlobKeeper for BlobStore {
    fn keep_for<'a>(
        &'a self,
        companion_id: &'a CompanionId,
        blob_ids: BTreeSet<BlobId>,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.keep(companion_id, blob_ids);
            Ok(())
        })
    }
}

/// The refusal of a blob this host does not hold, or may no longer read.
fn gone(blob_id: &BlobId) -> ApiError {
    ApiError::not_found(format!("blob {blob_id}"))
}

/// Whether a blob its TTL passed is still kept by a companion.
fn kept(inner: &Inner, blob_id: &BlobId) -> bool {
    inner.kept.values().any(|kept| kept.contains(blob_id))
}

/// Drops every blob whose time is up and that no history keeps alive.
fn evict_expired(inner: &mut Inner) -> Vec<BlobId> {
    let now = Timestamp::now().as_second();
    let expired: Vec<BlobId> = inner
        .blobs
        .iter()
        .filter(|(blob_id, blob)| blob.expires_at_unix_secs <= now && !kept(inner, blob_id))
        .map(|(blob_id, _)| blob_id.clone())
        .collect();
    for blob_id in &expired {
        remove(inner, blob_id);
    }
    expired
}

/// Drops the oldest blob nobody keeps, and only then the oldest kept one: the
/// size bound holds whatever the conversation still names, while a blob another
/// companion keeps is the last to go.
fn drop_one(inner: &mut Inner) -> Option<BlobId> {
    let unkept = inner
        .order
        .iter()
        .find(|blob_id| inner.blobs.contains_key(blob_id) && !kept(inner, blob_id))
        .cloned();
    let victim = unkept.or_else(|| {
        inner
            .order
            .iter()
            .find(|blob_id| inner.blobs.contains_key(blob_id))
            .cloned()
    })?;
    remove(inner, &victim);
    Some(victim)
}

/// Removes one blob and keeps the byte count and the order honest.
fn remove(inner: &mut Inner, blob_id: &BlobId) {
    if let Some(blob) = inner.blobs.remove(blob_id) {
        inner.total = inner.total.saturating_sub(blob.bytes);
    }
    inner.order.retain(|id| id != blob_id);
}

/// The media type an upload is kept under.
fn normalised_type(content_type: &str) -> String {
    let value = content_type.split(';').next().unwrap_or_default().trim();
    if value.is_empty() {
        OCTET_STREAM.to_owned()
    } else {
        value.to_ascii_lowercase()
    }
}

/// The content-addressed avatar store: `<state_dir>/avatars/<sha256>.vrm`.
#[derive(Clone, Debug)]
pub struct AvatarStore {
    directory: PathBuf,
}

impl AvatarStore {
    /// A store over `directory`.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Stores one avatar and answers the SHA-256 that names it. Writing the
    /// same bytes twice is free.
    pub fn put(&self, bytes: &[u8]) -> ApiResult<String> {
        if bytes.is_empty() {
            return Err(ApiError::invalid("body", "an avatar must carry bytes"));
        }
        if bytes.len() > MAX_AVATAR_BYTES {
            return Err(ApiError::invalid(
                "body",
                format!("an avatar may be at most {MAX_AVATAR_BYTES} bytes"),
            ));
        }
        let sha256 = hex::encode(Sha256::digest(bytes));
        let name = format!("{sha256}.vrm");
        let directory = PrivateDir::ensure(&self.directory).map_err(|error| {
            ApiError::internal(format!("the avatar folder is not writable: {error}"))
        })?;
        if directory.open_file(&name).is_ok() {
            // The same bytes are already here; an avatar is written once.
            return Ok(sha256);
        }
        directory
            .write_atomic_durable(&name, bytes)
            .map_err(|error| ApiError::internal(format!("the avatar was not saved: {error}")))?;
        Ok(sha256)
    }

    /// One stored avatar, or `None` when this host never saw those bytes.
    pub fn get(&self, sha256: &str) -> ApiResult<Vec<u8>> {
        if !is_hex_digest(sha256) {
            return Err(ApiError::invalid(
                "sha256",
                "an avatar is named by 64 lowercase hex digits",
            ));
        }
        let mut file = PrivateDir::open(&self.directory)
            .ok()
            .and_then(|directory| directory.open_file(format!("{sha256}.vrm")).ok())
            .ok_or_else(|| ApiError::not_found(format!("avatar {sha256}")))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .map_err(|error| ApiError::internal(format!("the avatar was not read: {error}")))?;
        Ok(bytes)
    }
}

/// Whether `value` is 64 lowercase hex digits.
///
/// The alphabet is spelled out rather than left to `is_ascii_hexdigit`, which
/// also accepts `A`-`F`: a digest is only ever written by `put` in lowercase, so
/// Windows and Linux must agree that `ABCD…` names nothing.
fn is_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(path: &Path, capacity: usize, ttl: Duration) -> BlobStore {
        BlobStore::open_with(
            crate::paths::HostDirs::from_state(path).blobs_dir(),
            capacity,
            ttl,
        )
        .expect("a blob folder")
    }

    fn desk() -> ClientId {
        ClientId::from("desk")
    }

    #[test]
    fn a_blob_is_on_disk_before_its_id_is_answered_and_survives_a_reopen() -> ApiResult<()> {
        let state = tempfile::tempdir().expect("temp dir");
        let uploaded = store(state.path(), MAX_BLOB_TOTAL, BLOB_TTL).put(
            b"png",
            "image/png",
            &ClientId::from("phone"),
        )?;
        let folder = state.path().join("blobs");
        for extension in ["bin", "json"] {
            assert!(
                folder
                    .join(format!("{}.{extension}", uploaded.blob_id))
                    .exists(),
                "the {extension} file is written before the id is answered"
            );
        }
        let reopened = store(state.path(), MAX_BLOB_TOTAL, BLOB_TTL);
        let data = reopened.read(&uploaded.blob_id).expect("the blob reloaded");
        assert_eq!(data.bytes, Bytes::from_static(b"png"));
        assert_eq!(data.media_type, "image/png");
        assert!(
            reopened.read(&BlobId::new_uuid()).is_none(),
            "a blob this host never held is gone, never empty bytes"
        );
        Ok(())
    }

    #[test]
    fn an_expired_blob_is_gone_and_leaves_no_file_behind() -> ApiResult<()> {
        let state = tempfile::tempdir().expect("temp dir");
        let store = store(state.path(), MAX_BLOB_TOTAL, Duration::ZERO);
        let uploaded = store.put(b"1234", "", &desk())?;
        assert!(store.read(&uploaded.blob_id).is_none());
        assert!(
            !state
                .path()
                .join("blobs")
                .join(format!("{}.bin", uploaded.blob_id))
                .exists()
        );
        assert!(
            store.put(b"", "", &desk()).is_err(),
            "an empty upload is refused"
        );
        Ok(())
    }

    #[test]
    fn a_kept_blob_outlives_its_ttl_until_no_companion_keeps_it() -> ApiResult<()> {
        // A TTL that has always passed, so keeping is the only thing that holds
        // a blob.
        let state = tempfile::tempdir().expect("temp dir");
        let store = store(state.path(), MAX_BLOB_TOTAL, Duration::ZERO);
        let uploaded = store.put(b"png", "image/png", &ClientId::from("phone"))?;
        let ene = CompanionId::from("ene");
        store.keep(&ene, BTreeSet::from([uploaded.blob_id.clone()]));
        assert!(
            store.read(&uploaded.blob_id).is_some(),
            "a blob a turn still names does not expire"
        );
        store.keep(
            &CompanionId::from("mio"),
            BTreeSet::from([uploaded.blob_id.clone()]),
        );
        store.keep(&ene, BTreeSet::new());
        assert!(
            store.read(&uploaded.blob_id).is_some(),
            "another companion still keeps it"
        );
        store.keep(&CompanionId::from("mio"), BTreeSet::new());
        assert!(
            store.read(&uploaded.blob_id).is_none(),
            "it goes once nobody keeps it and its time is up"
        );
        Ok(())
    }

    #[test]
    fn the_size_bound_drops_an_unkept_blob_before_a_kept_one_and_never_the_newest() -> ApiResult<()>
    {
        let state = tempfile::tempdir().expect("temp dir");
        let store = store(state.path(), 8, BLOB_TTL);
        let ene = CompanionId::from("ene");
        let kept = store.put(b"1234", "", &desk())?;
        store.keep(&ene, BTreeSet::from([kept.blob_id.clone()]));
        let loose = store.put(b"5678", "", &desk())?;
        let fresh = store.put(b"9012", "", &desk())?;
        assert!(
            store.read(&loose.blob_id).is_none(),
            "the oldest blob nobody keeps made room"
        );
        assert!(
            store.read(&kept.blob_id).is_some(),
            "a kept blob is the last to go"
        );
        assert!(
            store.read(&fresh.blob_id).is_some(),
            "what was just uploaded can still be sent"
        );

        // With everything kept the oldest one still makes room, so the bound holds.
        store.keep(
            &ene,
            BTreeSet::from([kept.blob_id.clone(), fresh.blob_id.clone()]),
        );
        let last = store.put(b"3456", "", &desk())?;
        assert!(store.read(&last.blob_id).is_some());
        assert!(
            store.read(&kept.blob_id).is_none(),
            "the oldest kept blob made room"
        );
        Ok(())
    }

    #[test]
    fn an_avatar_is_named_by_its_bytes_and_refuses_an_unknown_name() -> ApiResult<()> {
        let state = tempfile::tempdir().expect("temp dir");
        let store =
            AvatarStore::new(crate::paths::HostDirs::from_state(state.path()).avatars_dir());
        let sha = store.put(b"vrm bytes")?;
        assert_eq!(store.put(b"vrm bytes")?, sha, "the same bytes are one file");
        assert_eq!(store.get(&sha)?, b"vrm bytes");
        for name in ["0".repeat(64), "A".repeat(64), "not-a-digest".to_owned()] {
            assert!(store.get(&name).is_err(), "`{name}` names no avatar");
        }
        Ok(())
    }
}
