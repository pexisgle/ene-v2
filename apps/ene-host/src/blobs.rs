#![forbid(unsafe_code)]

//! The short-lived binary store and the content-addressed avatar store.
//!
//! A `blob_id` is the only way a binary travels between a client and the host:
//! the Control WS stays pure JSON (`docs/api.md` section 1). Blobs live in this
//! process's memory under a total-size LRU and a fifteen-minute TTL, and are
//! never written to the conversation log or the database. A blob a companion's
//! dialogue still names is kept past that TTL, until no history replays it any
//! more. Avatars do persist, named by the SHA-256 of their bytes, so a
//! companion's model is fetched once and verified forever.

use crate::auth::AuthPrincipal;
use crate::error::{ApiError, ApiResult};
use ene_domain::id::{BlobId, ClientId, CompanionId};
use ene_host_kernel::BlobKeeper;
use ene_plugin_abi::host::{BlobData, BlobReader, BoxFuture};
use ene_protocol::http::BlobUploadResponse;
use jiff::Timestamp;
use parking_lot::Mutex;
use private_fs::PrivateDir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The largest single blob the host accepts: 16 MiB.
pub const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// The most this process keeps in blobs at once: 64 MiB.
pub const MAX_BLOB_TOTAL: usize = 64 * 1024 * 1024;
/// How long an unreferenced blob is kept: fifteen minutes.
pub const BLOB_TTL: Duration = Duration::from_secs(15 * 60);
/// The largest avatar the host accepts: 64 MiB.
pub const MAX_AVATAR_BYTES: usize = 64 * 1024 * 1024;
/// The default media type of an uploaded blob.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// One stored blob.
#[derive(Clone, Debug)]
struct Blob {
    bytes: Vec<u8>,
    content_type: String,
    owner: ClientId,
    expires_at: Instant,
    readable_by: BTreeSet<ClientId>,
}

/// Persisted sidecar metadata for one file-backed blob.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct BlobMeta {
    content_type: String,
    owner: ClientId,
    expires_at_unix_secs: i64,
    readable_by: BTreeSet<ClientId>,
}

/// The bounded, short-lived blob store.
#[derive(Debug)]
pub struct BlobStore {
    inner: Mutex<Inner>,
    dir: Option<PathBuf>,
    ttl: Duration,
    capacity: usize,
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

impl Default for BlobStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BlobStore {
    /// An in-memory store with the documented bounds (for tests).
    pub fn new() -> Self {
        Self::with_limits(MAX_BLOB_TOTAL, BLOB_TTL)
    }

    /// A file-backed store under `<state_dir>/blobs` so blobs referenced by
    /// uncompressed turns survive host restarts.
    pub fn open(state_dir: &Path) -> ApiResult<Self> {
        let dir = state_dir.join("blobs");
        let directory = PrivateDir::ensure(&dir).map_err(|error| {
            ApiError::internal(format!("the blob folder is not writable: {error}"))
        })?;
        let mut inner = Inner::default();
        let now_unix = Timestamp::now().as_second();
        let now_instant = Instant::now();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut loaded: Vec<(i64, BlobId, Blob)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(meta_bytes) = std::fs::read(&path) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<BlobMeta>(&meta_bytes) else {
                    continue;
                };
                let bin_name = format!("{stem}.bin");
                let Ok(mut file) = directory.open_file(&bin_name) else {
                    continue;
                };
                let mut bytes = Vec::new();
                if std::io::Read::read_to_end(&mut file, &mut bytes).is_err() {
                    continue;
                }
                let remaining_secs = (meta.expires_at_unix_secs - now_unix).max(0) as u64;
                loaded.push((
                    meta.expires_at_unix_secs,
                    BlobId::from(stem),
                    Blob {
                        bytes,
                        content_type: meta.content_type,
                        owner: meta.owner,
                        expires_at: now_instant + Duration::from_secs(remaining_secs),
                        readable_by: meta.readable_by,
                    },
                ));
            }
            loaded.sort_by_key(|(expires, _, _)| *expires);
            for (_, blob_id, blob) in loaded {
                inner.total += blob.bytes.len();
                inner.order.push_back(blob_id.clone());
                inner.blobs.insert(blob_id, blob);
            }
        }
        Ok(Self {
            inner: Mutex::new(inner),
            dir: Some(dir),
            ttl: BLOB_TTL,
            capacity: MAX_BLOB_TOTAL,
        })
    }

    /// An in-memory store with explicit bounds, for tests and for a constrained host.
    pub fn with_limits(capacity: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            dir: None,
            ttl,
            capacity,
        }
    }

    /// Stores one upload and answers the id it got.
    pub fn put(
        &self,
        bytes: Vec<u8>,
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
        let content_type = normalised_type(content_type);
        let now = Timestamp::now();
        let seconds = i64::try_from(self.ttl.as_secs()).unwrap_or(900);
        let expires_ts = Timestamp::from_second(now.as_second() + seconds).unwrap_or(now);
        let expires_at = Instant::now() + self.ttl;
        let blob_id = BlobId::new_uuid();
        if let Some(dir) = self.dir.as_deref() {
            persist_blob(
                dir,
                &blob_id,
                &bytes,
                &BlobMeta {
                    content_type: content_type.clone(),
                    owner: owner.clone(),
                    expires_at_unix_secs: expires_ts.as_second(),
                    readable_by: BTreeSet::new(),
                },
            )?;
        }
        let mut inner = self.inner.lock();
        let mut removed = evict_expired(&mut inner);
        // Room is made before the upload is added: what the person sends now is
        // never the one to go, even when the conversation keeps all the rest.
        while inner.total + bytes.len() > self.capacity {
            match drop_one(&mut inner) {
                Some(victim) => removed.push(victim),
                None => break,
            }
        }
        inner.total += bytes.len();
        inner.order.push_back(blob_id.clone());
        inner.blobs.insert(
            blob_id.clone(),
            Blob {
                bytes,
                content_type,
                owner: owner.clone(),
                expires_at,
                readable_by: BTreeSet::new(),
            },
        );
        drop(inner);
        self.remove_files(&removed);
        Ok(BlobUploadResponse {
            blob_id,
            expires_at: expires_ts.to_string(),
        })
    }

    fn remove_files(&self, blob_ids: &[BlobId]) {
        let Some(dir) = self.dir.as_deref() else {
            return;
        };
        let Ok(directory) = PrivateDir::open(dir) else {
            return;
        };
        for blob_id in blob_ids {
            let _bin =
                directory.remove_file(format!("{blob_id}.bin"), private_fs::Durability::None);
            let _meta =
                directory.remove_file(format!("{blob_id}.json"), private_fs::Durability::None);
        }
    }

    /// One blob's bytes and media type.
    ///
    /// A `presence` device may read any live blob; a `node` device only the
    /// blobs it uploaded itself or one `node.invoke` explicitly opened for it.
    pub fn get(&self, blob_id: &BlobId, principal: &AuthPrincipal) -> ApiResult<(Vec<u8>, String)> {
        let mut inner = self.inner.lock();
        let removed = evict_expired(&mut inner);
        let outcome = inner
            .blobs
            .get(blob_id)
            .ok_or_else(|| ApiError::not_found(format!("blob {blob_id}")))
            .and_then(|blob| {
                if !readable(blob, principal) {
                    return Err(ApiError::forbidden(format!(
                        "blob {blob_id} was not opened to {}",
                        principal.client_id
                    )));
                }
                Ok((blob.bytes.clone(), blob.content_type.clone()))
            });
        drop(inner);
        self.remove_files(&removed);
        outcome
    }

    /// Checks that this device may read every one of `blob_ids`, without
    /// copying a byte: a message names what it carries, and the kernel reads it
    /// when the model is called.
    pub fn check_readable(&self, blob_ids: &[BlobId], principal: &AuthPrincipal) -> ApiResult<()> {
        let mut inner = self.inner.lock();
        let removed = evict_expired(&mut inner);
        let mut outcome = Ok(());
        for blob_id in blob_ids {
            match inner.blobs.get(blob_id) {
                None => {
                    outcome = Err(ApiError::not_found(format!("blob {blob_id}")));
                    break;
                }
                Some(blob) if !readable(blob, principal) => {
                    outcome = Err(ApiError::forbidden(format!(
                        "blob {blob_id} was not opened to {}",
                        principal.client_id
                    )));
                    break;
                }
                Some(_) => {}
            }
        }
        drop(inner);
        self.remove_files(&removed);
        outcome
    }

    /// Opens one blob to a node device, as `node.invoke.readable_blob_ids`
    /// does for one call.
    pub fn open_to(&self, blob_id: &BlobId, client_id: &ClientId) -> ApiResult<()> {
        let mut inner = self.inner.lock();
        let blob = inner
            .blobs
            .get_mut(blob_id)
            .ok_or_else(|| ApiError::not_found(format!("blob {blob_id}")))?;
        blob.readable_by.insert(client_id.clone());
        Ok(())
    }

    /// How many blobs are live now, and how many bytes they hold.
    pub fn size(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.blobs.len(), inner.total)
    }

    /// One live blob's bytes and media type, whoever asks for it.
    ///
    /// This is the read a plugin makes through
    /// [`BlobReader`](ene_plugin_abi::host::BlobReader): a plugin runs in this
    /// process with the person's own authority, so the per-device rule of
    /// [`BlobStore::get`] is not applied to it. A blob that expired, or that
    /// this host never held, answers `None` rather than empty bytes.
    pub fn read(&self, blob_id: &BlobId) -> Option<BlobData> {
        let mut inner = self.inner.lock();
        let removed = evict_expired(&mut inner);
        let data = inner.blobs.get(blob_id).map(|blob| BlobData {
            bytes: blob.bytes.clone(),
            media_type: blob.content_type.clone(),
        });
        drop(inner);
        self.remove_files(&removed);
        data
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

/// Whether this device may read one blob.
fn readable(blob: &Blob, principal: &AuthPrincipal) -> bool {
    principal.is_presence()
        || blob.owner == principal.client_id
        || blob.readable_by.contains(&principal.client_id)
}

/// Whether a blob its TTL passed is still kept by a companion.
fn kept(inner: &Inner, blob_id: &BlobId) -> bool {
    inner.kept.values().any(|kept| kept.contains(blob_id))
}

/// Drops every blob whose time is up and that no history keeps alive.
fn evict_expired(inner: &mut Inner) -> Vec<BlobId> {
    let now = Instant::now();
    let expired: Vec<BlobId> = inner
        .blobs
        .iter()
        .filter(|(blob_id, blob)| blob.expires_at <= now && !kept(inner, blob_id))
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

fn persist_blob(dir: &Path, blob_id: &BlobId, bytes: &[u8], meta: &BlobMeta) -> ApiResult<()> {
    let directory = PrivateDir::ensure(dir)
        .map_err(|error| ApiError::internal(format!("the blob folder is not writable: {error}")))?;
    let meta_bytes = serde_json::to_vec(meta)
        .map_err(|error| ApiError::internal(format!("blob metadata failed: {error}")))?;
    directory
        .write_atomic_durable(format!("{blob_id}.bin"), bytes)
        .map_err(|error| ApiError::internal(format!("the blob was not saved: {error}")))?;
    directory
        .write_atomic_durable(format!("{blob_id}.json"), &meta_bytes)
        .map_err(|error| ApiError::internal(format!("blob metadata was not saved: {error}")))?;
    Ok(())
}

/// Removes one blob and keeps the byte count and the order honest.
fn remove(inner: &mut Inner, blob_id: &BlobId) {
    if let Some(blob) = inner.blobs.remove(blob_id) {
        inner.total = inner.total.saturating_sub(blob.bytes.len());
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
    /// A store over `<state_dir>/avatars`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            directory: state_dir.join("avatars"),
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
        let name = format!("{sha256}.vrm");
        let directory = PrivateDir::open(&self.directory)
            .map_err(|_| ApiError::not_found(format!("avatar {sha256}")))?;
        let mut file = directory
            .open_file(&name)
            .map_err(|_| ApiError::not_found(format!("avatar {sha256}")))?;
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
    use ene_domain::types::ClientRole;

    fn principal(client_id: &str, presence: bool) -> AuthPrincipal {
        AuthPrincipal {
            client_id: ClientId::from(client_id),
            roles: if presence {
                vec![ClientRole::Presence, ClientRole::Node]
            } else {
                vec![ClientRole::Node]
            },
            label: client_id.to_owned(),
        }
    }

    #[test]
    fn a_blob_is_readable_by_a_presence_and_by_its_owner_only() -> ApiResult<()> {
        let store = BlobStore::new();
        let uploaded = store.put(b"png".to_vec(), "image/png", &ClientId::from("phone"))?;
        let (bytes, kind) = store.get(&uploaded.blob_id, &principal("desk", true))?;
        assert_eq!(bytes, b"png");
        assert_eq!(kind, "image/png");
        assert!(
            store
                .get(&uploaded.blob_id, &principal("phone", false))
                .is_ok()
        );
        assert!(
            store
                .get(&uploaded.blob_id, &principal("other-node", false))
                .is_err(),
            "another node may not read it"
        );
        store.open_to(&uploaded.blob_id, &ClientId::from("other-node"))?;
        assert!(
            store
                .get(&uploaded.blob_id, &principal("other-node", false))
                .is_ok(),
            "an opened blob is readable"
        );
        Ok(())
    }

    #[test]
    fn an_expired_blob_is_gone_and_the_total_size_is_bounded() -> ApiResult<()> {
        let store = BlobStore::with_limits(8, Duration::from_secs(0));
        let first = store.put(b"1234".to_vec(), "", &ClientId::from("desk"))?;
        assert_eq!(store.size(), (1, 4));
        assert!(store.get(&first.blob_id, &principal("desk", true)).is_err());
        assert_eq!(store.size(), (0, 0));

        let bounded = BlobStore::with_limits(6, BLOB_TTL);
        let one = bounded.put(b"1234".to_vec(), "", &ClientId::from("desk"))?;
        let two = bounded.put(b"5678".to_vec(), "", &ClientId::from("desk"))?;
        assert_eq!(bounded.size().1, 4, "the oldest blob made room");
        assert!(bounded.get(&one.blob_id, &principal("desk", true)).is_err());
        assert!(bounded.get(&two.blob_id, &principal("desk", true)).is_ok());
        assert!(
            bounded
                .put(Vec::new(), "", &ClientId::from("desk"))
                .is_err(),
            "an empty upload is refused"
        );
        Ok(())
    }

    #[test]
    fn an_avatar_is_content_addressed_and_rejected_when_unknown() -> ApiResult<()> {
        let state = tempfile::tempdir().expect("temp dir");
        let store = AvatarStore::new(state.path());
        let sha = store.put(b"vrm bytes")?;
        assert!(is_hex_digest(&sha));
        assert_eq!(store.put(b"vrm bytes")?, sha);
        assert_eq!(store.get(&sha)?, b"vrm bytes");
        assert!(store.get(&"0".repeat(64)).is_err());
        assert!(store.get("not-a-digest").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_plugin_reads_a_live_blob_by_id_and_an_expired_one_says_so() -> anyhow::Result<()> {
        use std::sync::Arc;

        let store = BlobStore::new();
        let uploaded = store.put(b"png".to_vec(), "image/png", &ClientId::from("phone"))?;
        let reader: Arc<dyn BlobReader> = Arc::new(store);
        let blob = reader.read_blob(&uploaded.blob_id).await?;
        assert_eq!(blob.bytes, b"png");
        assert_eq!(blob.media_type, "image/png");
        assert!(
            reader.read_blob(&BlobId::new_uuid()).await.is_err(),
            "an unknown blob is an error, never empty bytes"
        );

        let expired = BlobStore::with_limits(64, Duration::from_secs(0));
        let gone = expired.put(b"1234".to_vec(), "", &ClientId::from("desk"))?;
        assert!(
            BlobReader::read_blob(&expired, &gone.blob_id)
                .await
                .is_err(),
            "an expired blob is reported as gone"
        );
        Ok(())
    }

    #[test]
    fn a_kept_blob_outlives_its_ttl_until_no_companion_keeps_it() -> ApiResult<()> {
        // A TTL that has always passed, so keeping is the only thing that holds
        // a blob.
        let store = BlobStore::with_limits(MAX_BLOB_TOTAL, Duration::from_secs(0));
        let uploaded = store.put(b"png".to_vec(), "image/png", &ClientId::from("phone"))?;
        let ene = CompanionId::from("ene");
        let mio = CompanionId::from("mio");
        store.keep(&ene, BTreeSet::from([uploaded.blob_id.clone()]));
        assert!(
            store.read(&uploaded.blob_id).is_some(),
            "a blob a turn still names does not expire"
        );

        store.keep(&mio, BTreeSet::from([uploaded.blob_id.clone()]));
        store.keep(&ene, BTreeSet::new());
        assert!(
            store.read(&uploaded.blob_id).is_some(),
            "another companion still keeps it"
        );

        store.keep(&mio, BTreeSet::new());
        assert!(
            store.read(&uploaded.blob_id).is_none(),
            "it goes once nobody keeps it and its time is up"
        );
        Ok(())
    }

    #[test]
    fn the_size_bound_drops_an_unkept_blob_before_a_kept_one() -> ApiResult<()> {
        let store = BlobStore::with_limits(8, BLOB_TTL);
        let ene = CompanionId::from("ene");
        let kept = store.put(b"1234".to_vec(), "", &ClientId::from("desk"))?;
        store.keep(&ene, BTreeSet::from([kept.blob_id.clone()]));
        let loose = store.put(b"5678".to_vec(), "", &ClientId::from("desk"))?;
        let fresh = store.put(b"9012".to_vec(), "", &ClientId::from("desk"))?;

        assert!(
            store.read(&loose.blob_id).is_none(),
            "the oldest blob nobody keeps made room"
        );
        assert!(store.read(&kept.blob_id).is_some());
        assert!(store.read(&fresh.blob_id).is_some());
        assert!(store.size().1 <= 8, "the bound still holds");
        Ok(())
    }

    #[test]
    fn the_size_bound_holds_when_every_blob_is_kept() -> ApiResult<()> {
        let store = BlobStore::with_limits(8, BLOB_TTL);
        let ene = CompanionId::from("ene");
        let first = store.put(b"1234".to_vec(), "", &ClientId::from("desk"))?;
        let second = store.put(b"5678".to_vec(), "", &ClientId::from("desk"))?;
        store.keep(
            &ene,
            BTreeSet::from([first.blob_id.clone(), second.blob_id.clone()]),
        );
        let fresh = store.put(b"9012".to_vec(), "", &ClientId::from("desk"))?;

        assert!(
            store.read(&fresh.blob_id).is_some(),
            "what was just uploaded can still be sent"
        );
        assert!(
            store.read(&first.blob_id).is_none(),
            "the oldest kept blob made room"
        );
        assert!(store.read(&second.blob_id).is_some());
        assert!(store.size().1 <= 8, "the bound holds over everything");
        Ok(())
    }

    #[test]
    fn a_digest_is_lowercase_hex_only() {
        assert!(is_hex_digest(&"a".repeat(64)));
        assert!(is_hex_digest(&"0123456789abcdef".repeat(4)));
        assert!(
            !is_hex_digest(&"A".repeat(64)),
            "uppercase hex names no avatar on any platform"
        );
        assert!(
            !is_hex_digest(&format!("{}A", "0".repeat(63))),
            "one uppercase digit is enough to refuse the name"
        );
        assert!(!is_hex_digest(&"a".repeat(63)));
        assert!(!is_hex_digest(&"a".repeat(65)));
    }

    #[test]
    fn a_file_backed_blob_survives_reopening_the_store() -> ApiResult<()> {
        let state = tempfile::tempdir().expect("temp dir");
        let owner = ClientId::from("desk");
        let uploaded = {
            let store = BlobStore::open(state.path())?;
            store.put(b"persisted-png".to_vec(), "image/png", &owner)?
        };
        let reopened = BlobStore::open(state.path())?;
        let data = reopened.read(&uploaded.blob_id).expect("blob reloaded");
        assert_eq!(data.bytes, b"persisted-png");
        assert_eq!(data.media_type, "image/png");
        Ok(())
    }
}
