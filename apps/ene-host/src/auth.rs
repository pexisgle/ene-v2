#![forbid(unsafe_code)]

//! Device tokens, the pairing journey and the transport guard, per
//! `docs/api.md` sections 2-1 and 2-2.
//!
//! A bearer token is minted from 32 random bytes and never stored: the
//! `records` table keeps only its SHA-256 (`kind = "tokens"`), so a copied
//! database cannot be replayed as a credential. Pairing applications live in
//! `kind = "pairings"` and the approved token waits in this process's memory
//! until the device polls it once, so a claimed token never touches SQLite.
//!
//! [`HostGuard`] is the second layer the doc asks for: a loopback (or
//! explicitly named) `Host`, an `Origin` that is loopback or exactly listed in
//! `ENE_HOST_ALLOWED_ORIGINS`, and CORS headers echoed for those origins only —
//! never `*`.

use crate::error::{ApiError, ApiResult};
use ene_domain::id::ClientId;
use ene_domain::types::ClientRole;
use ene_protocol::http::{
    ClientSummary, CreatePairingRequest, CreatePairingResponse, PairingPollResponse, PairingStatus,
    derive_pairing_sas,
};
use ene_store::CoreStore;
use jiff::Timestamp;
use parking_lot::Mutex;
use private_fs::PrivateDir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use subtle::ConstantTimeEq;

/// The `records` kind of one paired device.
pub const KIND_CLIENTS: &str = "clients";
/// The `records` kind of one token hash, pointing at its device.
pub const KIND_TOKENS: &str = "tokens";
/// The `records` kind of one pairing application.
pub const KIND_PAIRINGS: &str = "pairings";
/// The `records` kind of one node's enabled switch.
pub const KIND_NODES: &str = "nodes";

/// The claim secret header `GET /v1/pairings/{id}` authenticates with.
pub const PAIRING_SECRET_HEADER: &str = "x-pairing-secret";

/// How long a pairing application stays answerable: ten minutes.
pub const PAIRING_TTL_SECONDS: i64 = 600;
/// How many applications may wait at once.
pub const MAX_PENDING_PAIRINGS: usize = 16;
/// The longest display name a device may declare (`docs/api.md` 3-2).
pub const MAX_LABEL_CHARS: usize = 256;
/// The longest half of the SAS material a device may send: it is a nonce, and
/// the code is derived from it, so a long one adds nothing but work.
pub const MAX_NONCE_CHARS: usize = 256;

/// A device that authenticated with its bearer token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthPrincipal {
    /// The device the token is bound to.
    pub client_id: ClientId,
    /// The roles the token grants.
    pub roles: Vec<ClientRole>,
    /// The display name the device paired with.
    pub label: String,
}

impl AuthPrincipal {
    /// Whether this device may reach the `presence` routes.
    pub fn is_presence(&self) -> bool {
        self.roles.contains(&ClientRole::Presence)
    }

    /// Whether this device may reach the `node` routes.
    pub fn is_node(&self) -> bool {
        self.roles.contains(&ClientRole::Node)
    }
}

/// A freshly minted device token. It is shown once and never stored.
#[derive(Clone, Debug)]
pub struct IssuedToken {
    /// The bearer token itself.
    pub token: String,
    /// The device it belongs to.
    pub client_id: ClientId,
    /// What it grants.
    pub roles: Vec<ClientRole>,
}

/// One paired device as stored. The token is represented by its hash only.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ClientRecord {
    label: String,
    roles: Vec<ClientRole>,
    token_sha256: String,
    paired_at: String,
}

/// One token hash, pointing at the device that holds it.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct TokenRecord {
    client_id: ClientId,
}

/// One node's enabled switch, kept beside the device it belongs to.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct NodeRecord {
    enabled: bool,
}

/// One pairing application as stored. Neither the claim secret nor the token
/// is kept: the first is represented by its hash, the second waits in memory
/// or in an owner-only file until the device collects it once.
///
/// The verification code is not stored either: both sides derive it from the
/// two nonces and the pairing id with
/// [`derive_pairing_sas`](ene_protocol::http::derive_pairing_sas), so the code
/// itself never travels over HTTP or into the database.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PairingRecord {
    /// The device that asked.
    pub client_id: ClientId,
    /// The name the device asked to be shown as.
    pub label: String,
    /// The roles it asked for.
    pub roles: Vec<ClientRole>,
    /// The device's half of the SAS material.
    pub client_nonce: String,
    /// The host's half of the SAS material.
    pub server_nonce: String,
    /// The SHA-256 of the claim secret, never the secret itself.
    pub claim_sha256: String,
    /// Where the application stands.
    pub status: PairingStatus,
    /// When it was created.
    pub created_at: String,
    /// When it stops being answerable.
    pub expires_at: String,
}

impl PairingRecord {
    /// The six-digit code the person compares on both screens, derived from the
    /// two nonces and the pairing id. Nothing derived from a TLS certificate is
    /// mixed in here: the host's answer is plain HTTP on this device.
    pub fn sas_code(&self, pairing_id: &str) -> String {
        derive_pairing_sas(pairing_id, &self.server_nonce, &self.client_nonce, None)
    }
}

/// The connection details the local desktop reads to find its host.
#[derive(Debug, Serialize)]
pub struct ConnectionFile<'a> {
    /// The base URL the host answers on.
    pub endpoint: &'a str,
    /// The owner-only bearer token every local call uses.
    pub token: &'a str,
    /// The device id that token is bound to.
    pub client_id: ClientId,
}

/// The host's authentication store over one core database.
#[derive(Clone, Debug)]
pub struct AuthStore {
    store: CoreStore,
    /// Tokens approved but not yet polled, by pairing id. Kept out of SQLite
    /// on purpose: a claimed token must never be recovered from disk as a
    /// database row.
    approved: std::sync::Arc<Mutex<BTreeMap<String, String>>>,
    /// Where an approval started by another process (the CLI) parks its token
    /// until the device polls it. Owner-only files, deleted on the first poll.
    token_dir: Option<std::sync::Arc<std::path::PathBuf>>,
}

impl AuthStore {
    /// The store over `store`.
    pub fn new(store: CoreStore) -> Self {
        Self {
            store,
            approved: std::sync::Arc::new(Mutex::new(BTreeMap::new())),
            token_dir: None,
        }
    }

    /// The same store, parking an approved token in `runtime_dir` so a
    /// command-line approval can be collected by the running host.
    pub fn with_token_dir(store: CoreStore, runtime_dir: &Path) -> Self {
        Self {
            token_dir: Some(std::sync::Arc::new(runtime_dir.join("pairings"))),
            ..Self::new(store)
        }
    }

    /// Mints an owner-only device token, stores its hash and writes the
    /// private `connection.json` the local desktop reads.
    ///
    /// `endpoint` is the base URL of the running host; `runtime_dir` must be a
    /// folder only this user can read.
    pub async fn issue_local_client(
        &self,
        client_id: &ClientId,
        label: &str,
        endpoint: &str,
        runtime_dir: &Path,
    ) -> ApiResult<IssuedToken> {
        let roles = vec![ClientRole::Presence, ClientRole::Node];
        let issued = self.store_client(client_id, label, &roles).await?;
        let file = ConnectionFile {
            endpoint,
            token: &issued.token,
            client_id: client_id.clone(),
        };
        self.publish_connection(runtime_dir, &file);
        Ok(issued)
    }

    /// Writes the private discovery file. A folder that cannot be made private
    /// is reported and skipped: the token is still usable, and the person is
    /// told why discovery is missing.
    fn publish_connection(&self, runtime_dir: &Path, file: &ConnectionFile<'_>) {
        let written = serde_json::to_vec(file)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                PrivateDir::ensure(runtime_dir)
                    .map_err(|error| error.to_string())?
                    .write_atomic_durable("connection.json", &bytes)
                    .map_err(|error| error.to_string())
            });
        match written {
            Ok(()) => {
                tracing::debug!(path = %runtime_dir.display(), "published the discovery file")
            }
            Err(error) => tracing::warn!(
                path = %runtime_dir.display(),
                %error,
                "the discovery file was not written, so local clients cannot find this host"
            ),
        }
    }

    /// Creates (or re-creates) one device record and its token hash.
    async fn store_client(
        &self,
        client_id: &ClientId,
        label: &str,
        roles: &[ClientRole],
    ) -> ApiResult<IssuedToken> {
        let token = random_token()?;
        let hash = token_hash(&token);
        let record = ClientRecord {
            label: label.to_owned(),
            roles: roles.to_vec(),
            token_sha256: hash.clone(),
            paired_at: Timestamp::now().to_string(),
        };
        let revision = self
            .store
            .get_record::<ClientRecord>(KIND_CLIENTS, client_id.as_str())
            .await?
            .map_or(0, |existing| existing.revision);
        if revision > 0 {
            // A re-paired device loses the token it had: only the newest one
            // may replace a live session.
            self.forget_token_of(client_id).await?;
        }
        self.store
            .put_record(KIND_CLIENTS, client_id.as_str(), revision, &record, &now())
            .await?;
        let pointed = TokenRecord {
            client_id: client_id.clone(),
        };
        self.store
            .put_record(KIND_TOKENS, &hash, 0, &pointed, &now())
            .await?;
        Ok(IssuedToken {
            token,
            client_id: client_id.clone(),
            roles: roles.to_vec(),
        })
    }

    /// Removes the token index row of one device.
    async fn forget_token_of(&self, client_id: &ClientId) -> ApiResult<()> {
        if let Some(record) = self
            .store
            .get_record::<ClientRecord>(KIND_CLIENTS, client_id.as_str())
            .await?
        {
            self.store
                .delete_record(KIND_TOKENS, &record.value.token_sha256)
                .await?;
        }
        Ok(())
    }

    /// The device a bearer token belongs to, or `None` when it is unknown or
    /// revoked. Only the hash is compared, in constant time.
    pub async fn authenticate_bearer(&self, token: &str) -> Option<AuthPrincipal> {
        if token.is_empty() {
            return None;
        }
        let hash = token_hash(token);
        let pointed = self
            .store
            .get_record::<TokenRecord>(KIND_TOKENS, &hash)
            .await
            .ok()??;
        let record = self
            .store
            .get_record::<ClientRecord>(KIND_CLIENTS, pointed.value.client_id.as_str())
            .await
            .ok()??;
        let stored = record.value.token_sha256.as_bytes();
        if !bool::from(stored.ct_eq(hash.as_bytes())) {
            return None;
        }
        Some(AuthPrincipal {
            client_id: pointed.value.client_id,
            roles: record.value.roles,
            label: record.value.label,
        })
    }

    /// Applies for a token bound to the request's `client_id`.
    ///
    /// The application carries both halves of the SAS material and never the
    /// verification code: the device compares the code it derives with the one
    /// the person sees here. The host's own client id is refused, so a paired
    /// device can never take this device's local authority.
    pub async fn create_pairing(
        &self,
        request: &CreatePairingRequest,
    ) -> ApiResult<CreatePairingResponse> {
        ene_domain::id::validate_slug(request.client_id.as_str())
            .map_err(|error| ApiError::invalid("client_id", error.to_string()))?;
        if request.client_id.as_str() == crate::server::LOCAL_CLIENT_ID {
            return Err(ApiError::forbidden(
                "the local client id is reserved for this host",
            ));
        }
        if request.label.trim().is_empty() || request.label.chars().count() > MAX_LABEL_CHARS {
            return Err(ApiError::invalid(
                "label",
                format!("a label of 1 to {MAX_LABEL_CHARS} characters is required"),
            ));
        }
        if request.roles.is_empty() {
            return Err(ApiError::invalid("roles", "at least one role is required"));
        }
        let client_nonce = request.client_nonce.trim();
        if client_nonce.is_empty() || client_nonce.chars().count() > MAX_NONCE_CHARS {
            return Err(ApiError::invalid(
                "client_nonce",
                format!("a client nonce of 1 to {MAX_NONCE_CHARS} characters is required"),
            ));
        }
        let created = Timestamp::now();
        let mut snapshot = self.pairings().await?;
        // An approval nobody collected expires with its application, so no
        // usable token waits on disk for ever.
        for (pairing_id, record) in &snapshot {
            if record.status == PairingStatus::Approved && expired(record, created) {
                self.take_token(pairing_id);
            }
        }
        snapshot.retain(|(_, record)| {
            record.status == PairingStatus::Pending && !expired(record, created)
        });
        if snapshot.len() >= MAX_PENDING_PAIRINGS {
            return Err(ApiError::rate_limited(format!(
                "{MAX_PENDING_PAIRINGS} pairing applications already wait; approve or cancel one first"
            )));
        }
        let pairing_id = format!("pair_{}", random_hex(8)?);
        let server_nonce = random_hex(16)?;
        let secret = random_token()?;
        let record = PairingRecord {
            client_id: request.client_id.clone(),
            label: request.label.trim().to_owned(),
            roles: request.roles.clone(),
            client_nonce: client_nonce.to_owned(),
            server_nonce: server_nonce.clone(),
            claim_sha256: token_hash(&secret),
            status: PairingStatus::Pending,
            created_at: created.to_string(),
            expires_at: plus_seconds(created, PAIRING_TTL_SECONDS).to_string(),
        };
        self.store
            .put_record(KIND_PAIRINGS, &pairing_id, 0, &record, &now())
            .await?;
        tracing::info!(
            pairing = %pairing_id,
            client = %request.client_id,
            "a device asked to pair"
        );
        Ok(CreatePairingResponse {
            pairing_id,
            server_nonce,
            secret,
            expires_at: record.expires_at,
        })
    }

    /// Approves a waiting application and mints the token the device will
    /// collect once. Approving twice is not an error.
    pub async fn approve_pairing(&self, pairing_id: &str) -> ApiResult<()> {
        let (record, revision) = self.pairing(pairing_id).await?;
        match record.status {
            PairingStatus::Approved | PairingStatus::Consumed => return Ok(()),
            PairingStatus::Pending => {}
            PairingStatus::Expired => {
                return Err(ApiError::conflict("the pairing application expired"));
            }
            PairingStatus::Cancelled => {
                return Err(ApiError::conflict("the pairing application was cancelled"));
            }
        }
        if expired(&record, Timestamp::now()) {
            self.set_status(pairing_id, &record, revision, PairingStatus::Expired)
                .await?;
            return Err(ApiError::conflict("the pairing application expired"));
        }
        let issued = self
            .store_client(&record.client_id, &record.label, &record.roles)
            .await?;
        self.park_token(pairing_id, &issued.token);
        self.approved
            .lock()
            .insert(pairing_id.to_owned(), issued.token);
        self.set_status(pairing_id, &record, revision, PairingStatus::Approved)
            .await?;
        tracing::info!(pairing = %pairing_id, client = %record.client_id, "a pairing was approved");
        Ok(())
    }

    /// Parks an approved token where the device's poll can collect it once.
    ///
    /// It goes to `None` when no token directory was configured (an embedded
    /// host whose polls share this process's memory).
    fn park_token(&self, pairing_id: &str, token: &str) {
        let Some(directory) = self.token_dir.as_deref() else {
            return;
        };
        let written = PrivateDir::ensure(directory)
            .map_err(|error| error.to_string())
            .and_then(|dir| {
                dir.write_atomic_durable(format!("{pairing_id}.token"), token.as_bytes())
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = written {
            tracing::warn!(pairing = %pairing_id, %error, "the approved token was not parked");
        }
    }

    /// Takes the token of one application from wherever it waits, so it is
    /// handed out once and no copy stays behind.
    fn take_token(&self, pairing_id: &str) -> Option<String> {
        let held = self.approved.lock().remove(pairing_id);
        let parked = self.take_parked_token(pairing_id);
        held.or(parked)
    }

    /// Takes the parked token of one application, so it is handed out once.
    fn take_parked_token(&self, pairing_id: &str) -> Option<String> {
        let directory = self.token_dir.as_deref()?;
        let name = format!("{pairing_id}.token");
        let mut file = PrivateDir::open(directory).ok()?.open_file(&name).ok()?;
        let mut token = String::new();
        std::io::Read::read_to_string(&mut file, &mut token).ok()?;
        drop(file);
        let _removed = PrivateDir::open(directory)
            .ok()
            .and_then(|dir| dir.remove_file(&name, private_fs::Durability::None).ok());
        let token = token.trim().to_owned();
        (!token.is_empty()).then_some(token)
    }

    /// Polls one application with its claim secret. The token is handed out
    /// exactly once: the second poll answers [`PairingStatus::Consumed`] with
    /// no token.
    pub async fn poll_pairing(
        &self,
        pairing_id: &str,
        claim_secret: &str,
    ) -> ApiResult<PairingPollResponse> {
        let (record, revision) = self.pairing(pairing_id).await?;
        let offered = token_hash(claim_secret);
        if !bool::from(offered.as_bytes().ct_eq(record.claim_sha256.as_bytes())) {
            return Err(ApiError::unauthorized(
                "the pairing claim secret does not match",
            ));
        }
        let mut status = record.status;
        let collectable = matches!(status, PairingStatus::Pending | PairingStatus::Approved);
        if collectable && expired(&record, Timestamp::now()) {
            self.take_token(pairing_id);
            self.set_status(pairing_id, &record, revision, PairingStatus::Expired)
                .await?;
            status = PairingStatus::Expired;
        }
        let token = if status == PairingStatus::Approved {
            self.take_token(pairing_id)
        } else {
            None
        };
        if token.is_some() {
            self.set_status(pairing_id, &record, revision, PairingStatus::Consumed)
                .await?;
            status = PairingStatus::Approved;
        }
        Ok(PairingPollResponse {
            status,
            roles: record.roles,
            token,
            expires_at: Some(record.expires_at),
        })
    }

    /// Cancels an application; cancelling one that is gone is not an error.
    pub async fn cancel_pairing(&self, pairing_id: &str) -> ApiResult<()> {
        // An approval started by another process (the CLI) parks its token in
        // an owner-only file; a cancellation takes it back, so a cancelled
        // pairing never leaves a usable token on disk.
        let _token = self.take_token(pairing_id);
        let Some((record, revision)) = self.maybe_pairing(pairing_id).await? else {
            return Ok(());
        };
        if record.status == PairingStatus::Consumed {
            return Ok(());
        }
        self.set_status(pairing_id, &record, revision, PairingStatus::Cancelled)
            .await
    }

    /// The verification code one application shows on both screens, derived
    /// from its two nonces and its id.
    pub async fn pairing_code(&self, pairing_id: &str) -> ApiResult<String> {
        Ok(self.pairing(pairing_id).await?.0.sas_code(pairing_id))
    }

    /// Every paired device, in id order.
    pub async fn list_clients(&self) -> ApiResult<Vec<ClientSummary>> {
        Ok(self
            .store
            .list_records::<ClientRecord>(KIND_CLIENTS)
            .await?
            .into_iter()
            .map(|record| ClientSummary {
                client_id: ClientId::from(record.id),
                label: record.value.label,
                roles: record.value.roles,
                paired_at: record.value.paired_at,
                revision: record.revision,
            })
            .collect())
    }

    /// Revokes a device's token. Revoking an unknown device is not an error.
    pub async fn revoke_client(&self, client_id: &ClientId) -> ApiResult<()> {
        self.forget_token_of(client_id).await?;
        self.store
            .delete_record(KIND_CLIENTS, client_id.as_str())
            .await?;
        self.store
            .delete_record(KIND_NODES, client_id.as_str())
            .await?;
        tracing::info!(client = %client_id, "a device was revoked");
        Ok(())
    }

    /// Whether one node may take calls, and the revision it was last written
    /// at. A node that was never paused is enabled.
    pub async fn node_enabled(&self, client_id: &ClientId) -> ApiResult<(bool, u64)> {
        Ok(self
            .store
            .get_record::<NodeRecord>(KIND_NODES, client_id.as_str())
            .await?
            .map_or((true, 0), |record| (record.value.enabled, record.revision)))
    }

    /// Pauses or resumes one node's tool publication.
    pub async fn set_node_enabled(
        &self,
        client_id: &ClientId,
        enabled: bool,
        revision: u64,
    ) -> ApiResult<u64> {
        self.store
            .get_record::<ClientRecord>(KIND_CLIENTS, client_id.as_str())
            .await?
            .ok_or_else(|| ApiError::not_found(format!("client {client_id}")))?;
        Ok(self
            .store
            .put_record(
                KIND_NODES,
                client_id.as_str(),
                revision,
                &NodeRecord { enabled },
                &now(),
            )
            .await?)
    }

    /// One stored device, for the CLI's list output.
    pub async fn client(&self, client_id: &ClientId) -> ApiResult<Option<ClientSummary>> {
        Ok(self
            .list_clients()
            .await?
            .into_iter()
            .find(|client| &client.client_id == client_id))
    }

    /// Every pairing application still worth showing, oldest first.
    pub async fn pairings(&self) -> ApiResult<Vec<(String, PairingRecord)>> {
        Ok(self
            .store
            .list_records::<PairingRecord>(KIND_PAIRINGS)
            .await?
            .into_iter()
            .map(|record| (record.id, record.value))
            .collect())
    }

    /// One application with the revision its next write must base on.
    async fn pairing(&self, pairing_id: &str) -> ApiResult<(PairingRecord, u64)> {
        self.maybe_pairing(pairing_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("pairing {pairing_id}")))
    }

    async fn maybe_pairing(&self, pairing_id: &str) -> ApiResult<Option<(PairingRecord, u64)>> {
        Ok(self
            .store
            .get_record::<PairingRecord>(KIND_PAIRINGS, pairing_id)
            .await?
            .map(|record| (record.value, record.revision)))
    }

    async fn set_status(
        &self,
        pairing_id: &str,
        record: &PairingRecord,
        revision: u64,
        status: PairingStatus,
    ) -> ApiResult<()> {
        let mut next = record.clone();
        next.status = status;
        self.store
            .put_record(KIND_PAIRINGS, pairing_id, revision, &next, &now())
            .await?;
        Ok(())
    }
}

/// Whether one application has run out of time.
fn expired(record: &PairingRecord, now: Timestamp) -> bool {
    record
        .expires_at
        .parse::<Timestamp>()
        .is_ok_and(|expires_at| expires_at <= now)
}

/// The SHA-256 of a token or claim secret, as lowercase hex.
fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// 32 cryptographically random bytes, as hex.
fn random_token() -> ApiResult<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::internal(format!("no randomness is available: {error}")))?;
    Ok(hex::encode(bytes))
}

/// `count` random bytes, as hex.
fn random_hex(count: usize) -> ApiResult<String> {
    let mut bytes = vec![0_u8; count];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::internal(format!("no randomness is available: {error}")))?;
    Ok(hex::encode(bytes))
}

/// Now, as an ISO 8601 instant.
fn now() -> String {
    Timestamp::now().to_string()
}

/// `from` moved `seconds` into the future.
fn plus_seconds(from: Timestamp, seconds: i64) -> Timestamp {
    Timestamp::from_second(from.as_second() + seconds).unwrap_or(from)
}

/// The `Host` / `Origin` / CORS rules of `docs/api.md` 2-2.
#[derive(Clone, Debug, Default)]
pub struct HostGuard {
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

impl HostGuard {
    /// A guard that accepts loopback plus these exact authorities and origins.
    pub fn new(allowed_hosts: Vec<String>, allowed_origins: Vec<String>) -> Self {
        Self {
            allowed_hosts: allowed_hosts
                .into_iter()
                .map(|entry| entry.trim().to_ascii_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
            allowed_origins: allowed_origins
                .into_iter()
                .map(|entry| entry.trim().trim_end_matches('/').to_owned())
                .filter(|entry| !entry.is_empty())
                .collect(),
        }
    }

    /// Whether `host` (the `Host` header, or the HTTP/2 authority) names this
    /// host: a loopback name, or one the person listed.
    pub fn accepts_host(&self, host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase();
        is_loopback_authority(&host) || self.allowed_hosts.iter().any(|own| own == &host)
    }

    /// Whether `origin` may be called from a browser: a loopback origin, or one
    /// the person listed exactly.
    pub fn accepts_origin(&self, origin: &str) -> bool {
        let origin = origin.trim().trim_end_matches('/');
        origin_is_loopback(origin) || self.allowed_origins.iter().any(|own| own == origin)
    }

    /// The origin echoed in `Access-Control-Allow-Origin`, when a browser may
    /// read this host's answers. Only an explicitly listed origin is echoed, so
    /// `*` can never appear.
    pub fn cors_origin<'a>(&self, origin: Option<&'a str>) -> Option<&'a str> {
        let origin = origin?;
        self.allowed_origins
            .iter()
            .find(|own| own.as_str() == origin.trim().trim_end_matches('/'))
            .map(|_| origin)
    }

    /// The origins the person listed, for the settings screen.
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }
}

/// Whether an authority names this machine.
fn is_loopback_authority(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    // `0.0.0.0` is deliberately absent: a browser that resolves a name to it
    // ("0.0.0.0 Day") would otherwise reach this host as if it were loopback.
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

/// Whether an origin is this machine: a loopback name with any port.
fn origin_is_loopback(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "http" | "https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    is_loopback_authority(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: &str) -> ClientId {
        ClientId::from(id)
    }

    async fn auth() -> AuthStore {
        AuthStore::new(CoreStore::open_in_memory().await.expect("store"))
    }

    /// An application from `client_id`, carrying `nonce` as its half of the SAS
    /// material.
    fn application(client_id: &str, nonce: &str) -> CreatePairingRequest {
        CreatePairingRequest {
            client_id: client(client_id),
            label: format!("{client_id} device"),
            roles: vec![ClientRole::Presence],
            client_nonce: nonce.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_token_is_stored_only_as_its_hash_and_authenticates() -> ApiResult<()> {
        let auth = auth().await;
        let issued = auth
            .store_client(&client("desk"), "My PC", &[ClientRole::Presence])
            .await?;
        let principal = auth
            .authenticate_bearer(&issued.token)
            .await
            .expect("the token authenticates");
        assert_eq!(principal.client_id, client("desk"));
        assert_eq!(principal.roles, vec![ClientRole::Presence]);
        assert!(auth.authenticate_bearer("nope").await.is_none());
        assert!(auth.authenticate_bearer("").await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_pairing_hands_the_token_out_exactly_once() -> ApiResult<()> {
        let auth = auth().await;
        let created = auth
            .create_pairing(&application("phone", "client-nonce-1"))
            .await?;
        assert_eq!(created.server_nonce.len(), 32);
        assert_eq!(created.pairing_id.len(), 5 + 16);
        assert_eq!(
            auth.pairing_code(&created.pairing_id).await?,
            derive_pairing_sas(
                &created.pairing_id,
                &created.server_nonce,
                "client-nonce-1",
                None
            ),
            "the code the person sees is the one the device derives"
        );

        let waiting = auth
            .poll_pairing(&created.pairing_id, &created.secret)
            .await?;
        assert_eq!(waiting.status, PairingStatus::Pending);
        assert_eq!(waiting.token, None);

        assert!(
            auth.poll_pairing(&created.pairing_id, "wrong")
                .await
                .is_err(),
            "a wrong claim secret is refused"
        );
        auth.approve_pairing(&created.pairing_id).await?;
        let approved = auth
            .poll_pairing(&created.pairing_id, &created.secret)
            .await?;
        assert_eq!(approved.status, PairingStatus::Approved);
        let token = approved.token.expect("the token is handed out once");
        assert_eq!(
            auth.authenticate_bearer(&token)
                .await
                .expect("the minted token works")
                .client_id,
            client("phone")
        );

        let again = auth
            .poll_pairing(&created.pairing_id, &created.secret)
            .await?;
        assert_eq!(again.status, PairingStatus::Consumed);
        assert_eq!(again.token, None, "the token is never repeated");
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_pairing_never_hands_out_a_token() -> ApiResult<()> {
        let auth = auth().await;
        let created = auth
            .create_pairing(&application("phone", "client-nonce-2"))
            .await?;
        auth.cancel_pairing(&created.pairing_id).await?;
        let polled = auth
            .poll_pairing(&created.pairing_id, &created.secret)
            .await?;
        assert_eq!(polled.status, PairingStatus::Cancelled);
        assert!(polled.token.is_none());
        auth.cancel_pairing("pair_missing").await?;
        Ok(())
    }

    #[tokio::test]
    async fn revoking_a_device_stops_its_token() -> ApiResult<()> {
        let auth = auth().await;
        let issued = auth
            .store_client(&client("desk"), "My PC", &[ClientRole::Presence])
            .await?;
        assert!(auth.authenticate_bearer(&issued.token).await.is_some());
        auth.revoke_client(&client("desk")).await?;
        assert!(auth.authenticate_bearer(&issued.token).await.is_none());
        assert_eq!(auth.list_clients().await?.len(), 0);
        auth.revoke_client(&client("ghost")).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_node_switch_is_optimistically_locked() -> ApiResult<()> {
        let auth = auth().await;
        auth.store_client(&client("raspi"), "Pi", &[ClientRole::Node])
            .await?;
        assert_eq!(auth.node_enabled(&client("raspi")).await?, (true, 0));
        assert_eq!(auth.set_node_enabled(&client("raspi"), false, 0).await?, 1);
        assert_eq!(auth.node_enabled(&client("raspi")).await?, (false, 1));
        assert!(
            auth.set_node_enabled(&client("raspi"), true, 0)
                .await
                .is_err(),
            "a stale revision is refused"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_pairing_takes_its_parked_token_back() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = AuthStore::with_token_dir(
            CoreStore::open_in_memory().await.expect("store"),
            runtime.path(),
        );
        let created = auth
            .create_pairing(&application("laptop", "client-nonce-3"))
            .await?;
        auth.approve_pairing(&created.pairing_id).await?;
        let parked = runtime
            .path()
            .join("pairings")
            .join(format!("{}.token", created.pairing_id));
        assert!(
            parked.exists(),
            "an approval parks the token the device collects once"
        );

        auth.cancel_pairing(&created.pairing_id).await?;
        assert!(
            !parked.exists(),
            "a cancelled pairing leaves no token file on disk"
        );
        Ok(())
    }

    #[test]
    fn the_guard_keeps_loopback_and_listed_hosts_and_echoes_no_wildcard() {
        let guard = HostGuard::new(
            vec!["my-pc.tailnet.ts.net".to_owned()],
            vec!["https://app.example.com".to_owned()],
        );
        assert!(guard.accepts_host("127.0.0.1:8080"));
        assert!(guard.accepts_host("localhost:5173"));
        assert!(guard.accepts_host("[::1]:5173"));
        assert!(guard.accepts_host("my-pc.tailnet.ts.net"));
        assert!(!guard.accepts_host("evil.example.com"));
        assert!(
            !guard.accepts_host("0.0.0.0:8080"),
            "a wildcard bind is not a loopback name"
        );

        assert!(guard.accepts_origin("http://localhost:5173"));
        assert!(guard.accepts_origin("https://app.example.com"));
        assert!(!guard.accepts_origin("https://evil.example.com"));
        assert!(
            !guard.accepts_origin("http://0.0.0.0:5173"),
            "a wildcard address is not a loopback origin"
        );
        assert_eq!(
            guard.cors_origin(Some("https://app.example.com")),
            Some("https://app.example.com")
        );
        assert_eq!(guard.cors_origin(Some("https://evil.example.com")), None);
        assert_eq!(guard.cors_origin(None), None);
    }

    #[tokio::test]
    async fn the_sas_code_is_six_digits_and_differs_with_either_nonce() -> ApiResult<()> {
        let auth = auth().await;
        let one = auth
            .create_pairing(&application("phone", "nonce-a"))
            .await?;
        let code = auth.pairing_code(&one.pairing_id).await?;
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(
            code,
            derive_pairing_sas(&one.pairing_id, &one.server_nonce, "nonce-a", None),
            "both sides derive the same number"
        );

        let two = auth
            .create_pairing(&application("watch", "nonce-b"))
            .await?;
        assert_ne!(
            auth.pairing_code(&two.pairing_id).await?,
            derive_pairing_sas(&two.pairing_id, &two.server_nonce, "nonce-a", None),
            "a device that sends another nonce shows another code"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_local_client_id_cannot_be_applied_for_and_a_nonce_is_required() -> ApiResult<()> {
        let auth = auth().await;
        let refused = auth
            .create_pairing(&application(crate::server::LOCAL_CLIENT_ID, "nonce"))
            .await
            .expect_err("a remote device may not become this host's own client");
        assert_eq!(refused.status, axum::http::StatusCode::FORBIDDEN);

        for nonce in ["", "   "] {
            let refused = auth
                .create_pairing(&application("phone", nonce))
                .await
                .expect_err("an empty nonce is refused");
            assert_eq!(refused.payload.field.as_deref(), Some("client_nonce"));
        }
        let long = "a".repeat(MAX_NONCE_CHARS + 1);
        let refused = auth
            .create_pairing(&application("phone", &long))
            .await
            .expect_err("an over-long nonce is refused");
        assert_eq!(refused.payload.field.as_deref(), Some("client_nonce"));
        assert!(
            auth.pairings().await?.is_empty(),
            "a refused application is never stored"
        );
        Ok(())
    }
}
