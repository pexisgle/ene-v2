#![forbid(unsafe_code)]

//! Device tokens, the pairing journey and the transport guard, per
//! `docs/api.md` sections 2-1 and 2-2.
//!
//! A bearer token is minted from 32 random bytes and never stored: the
//! `records` table keeps only its SHA-256 (`kind = "tokens"`), so a copied
//! database cannot be replayed as a credential. Pairing applications live in
//! `kind = "pairings"`, and an approved token waits in an owner-only file until
//! the device polls it once, so a claimed token never touches SQLite.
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
use ene_store::clients::NewClient;
use jiff::Timestamp;
use private_fs::PrivateDir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subtle::ConstantTimeEq;

/// The `records` kind of one pairing application.
const KIND_PAIRINGS: &str = "pairings";

/// The claim secret header `GET /v1/pairings/{id}` authenticates with.
pub const PAIRING_SECRET_HEADER: &str = "x-pairing-secret";

/// How long a pairing application stays answerable: ten minutes.
const PAIRING_TTL_SECONDS: i64 = 600;
/// How many applications may wait at once.
const MAX_PENDING_PAIRINGS: usize = 16;
/// The longest display name a device may declare (`docs/api.md` 3-2).
const MAX_LABEL_CHARS: usize = 256;
/// The longest half of the SAS material a device may send: it is a nonce, and
/// the code is derived from it, so a long one adds nothing but work.
const MAX_NONCE_CHARS: usize = 256;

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

/// One pairing application as stored. Neither the claim secret nor the token
/// is kept: the first is represented by its hash, the second waits in an
/// owner-only file until the device collects it once.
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
struct ConnectionFile<'a> {
    /// The base URL the host answers on.
    endpoint: &'a str,
    /// The owner-only bearer token every local call uses.
    token: &'a str,
    /// The device id that token is bound to.
    client_id: &'a ClientId,
}

/// The host's authentication store over one core database.
#[derive(Clone, Debug)]
pub struct AuthStore {
    store: CoreStore,
    /// The private runtime folder: `connection.json` and the paired tokens.
    runtime: Arc<PathBuf>,
}

impl AuthStore {
    /// The store parking its tokens in `runtime_dir`, an owner-only folder.
    pub fn with_token_dir(store: CoreStore, runtime_dir: &Path) -> Self {
        Self {
            store,
            runtime: Arc::new(runtime_dir.to_owned()),
        }
    }

    /// Mints an owner-only device token, stores its hash and writes the
    /// private `connection.json` the local desktop reads.
    ///
    /// `endpoint` is the base URL of the running host.
    pub async fn issue_local_client(
        &self,
        client_id: &ClientId,
        label: &str,
        endpoint: &str,
    ) -> ApiResult<IssuedToken> {
        let issued = self
            .store_client(client_id, label, &[ClientRole::Presence, ClientRole::Node])
            .await?;
        self.publish_connection(endpoint, &issued);
        Ok(issued)
    }

    /// Writes the private discovery file. A folder that cannot be made private
    /// is reported and skipped: the token is still usable, and the person is
    /// told why discovery is missing.
    fn publish_connection(&self, endpoint: &str, issued: &IssuedToken) {
        let file = ConnectionFile {
            endpoint,
            token: &issued.token,
            client_id: &issued.client_id,
        };
        let written = serde_json::to_vec(&file)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                PrivateDir::ensure(self.runtime.as_path())
                    .map_err(|error| error.to_string())?
                    .write_atomic_durable("connection.json", &bytes)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = written {
            tracing::warn!(
                path = %self.runtime.display(),
                %error,
                "the discovery file was not written, so local clients cannot find this host"
            );
        }
    }

    /// Creates (or re-creates) one device row and its token hash atomically.
    async fn store_client(
        &self,
        client_id: &ClientId,
        label: &str,
        roles: &[ClientRole],
    ) -> ApiResult<IssuedToken> {
        let token = random_hex(32)?;
        let new = NewClient {
            client_id: client_id.clone(),
            token_sha256: token_hash(&token),
            label: label.to_owned(),
            roles: roles.to_vec(),
            paired_at: now(),
        };
        self.store.upsert_client(&new).await?;
        Ok(IssuedToken {
            token,
            client_id: client_id.clone(),
            roles: roles.to_vec(),
        })
    }

    /// The device a bearer token belongs to, or `None` when it is unknown or
    /// revoked. Only the hash is compared, in constant time.
    pub async fn authenticate_bearer(&self, token: &str) -> Option<AuthPrincipal> {
        if token.is_empty() {
            return None;
        }
        let hash = token_hash(token);
        let client = self.store.find_client_by_token_hash(&hash).await.ok()??;
        if !bool::from(client.token_sha256.as_bytes().ct_eq(hash.as_bytes())) {
            return None;
        }
        Some(AuthPrincipal {
            client_id: client.client_id,
            roles: client.roles,
            label: client.label,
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
        let mut waiting = self.pairings().await?;
        // An approval nobody collected expires with its application, so no
        // usable token waits on disk for ever.
        for (pairing_id, record) in &waiting {
            if record.status == PairingStatus::Approved && expired(record, created) {
                take_token(&self.runtime, pairing_id);
            }
        }
        waiting.retain(|(_, record)| {
            record.status == PairingStatus::Pending && !expired(record, created)
        });
        if waiting.len() >= MAX_PENDING_PAIRINGS {
            return Err(ApiError::rate_limited(format!(
                "{MAX_PENDING_PAIRINGS} pairing applications already wait; approve or cancel one first"
            )));
        }
        let pairing_id = format!("pair_{}", random_hex(8)?);
        let server_nonce = random_hex(16)?;
        let secret = random_hex(32)?;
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
    ///
    /// The token is on disk before the application turns approved: a file that
    /// cannot be written is a typed failure, and the application stays pending
    /// so the person can approve it again.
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
        self.park_token(pairing_id, &issued.token)?;
        self.set_status(pairing_id, &record, revision, PairingStatus::Approved)
            .await?;
        tracing::info!(pairing = %pairing_id, client = %record.client_id, "a pairing was approved");
        Ok(())
    }

    /// Parks an approved token where the device's poll collects it once.
    fn park_token(&self, pairing_id: &str, token: &str) -> ApiResult<()> {
        PrivateDir::ensure(self.tokens())
            .map_err(|error| error.to_string())
            .and_then(|directory| {
                directory
                    .write_atomic_durable(format!("{pairing_id}.token"), token.as_bytes())
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| {
                ApiError::internal(format!("the approved token was not parked: {error}"))
            })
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
        if matches!(status, PairingStatus::Pending | PairingStatus::Approved)
            && expired(&record, Timestamp::now())
        {
            take_token(&self.runtime, pairing_id);
            self.set_status(pairing_id, &record, revision, PairingStatus::Expired)
                .await?;
            status = PairingStatus::Expired;
        }
        let token = if status == PairingStatus::Approved {
            take_token(&self.runtime, pairing_id)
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
    ///
    /// The parked token goes with it, so a cancelled pairing never leaves a
    /// usable token on disk.
    pub async fn cancel_pairing(&self, pairing_id: &str) -> ApiResult<()> {
        let _token = take_token(&self.runtime, pairing_id);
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
            .list_clients()
            .await?
            .into_iter()
            .map(|client| ClientSummary {
                client_id: client.client_id,
                label: client.label,
                roles: client.roles,
                paired_at: client.paired_at,
                revision: client.revision,
            })
            .collect())
    }

    /// Revokes a device's token. Revoking an unknown device is not an error.
    pub async fn revoke_client(&self, client_id: &ClientId) -> ApiResult<()> {
        self.store.delete_client(client_id).await?;
        tracing::info!(client = %client_id, "a device was revoked");
        Ok(())
    }

    /// Whether one node may take calls, and the revision it was last written
    /// at. A node that was never paused is enabled.
    pub async fn node_enabled(&self, client_id: &ClientId) -> ApiResult<(bool, u64)> {
        Ok(self
            .store
            .get_client(client_id)
            .await?
            .map_or((true, 0), |client| {
                (client.node_enabled, client.node_revision)
            }))
    }

    /// Pauses or resumes one node.
    pub async fn set_node_enabled(
        &self,
        client_id: &ClientId,
        enabled: bool,
        revision: u64,
    ) -> ApiResult<u64> {
        Ok(self
            .store
            .set_client_node_enabled(client_id, enabled, revision, &now())
            .await?)
    }

    /// Every pairing application, oldest first.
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

    /// The owner-only folder an approved token waits in.
    fn tokens(&self) -> PathBuf {
        self.runtime.join("pairings")
    }
}

/// Takes the parked token of one application, so it is handed out once and no
/// copy stays behind.
fn take_token(runtime_dir: &Path, pairing_id: &str) -> Option<String> {
    let directory = PrivateDir::open(runtime_dir.join("pairings")).ok()?;
    let name = format!("{pairing_id}.token");
    let mut file = directory.open_file(&name).ok()?;
    let mut token = String::new();
    std::io::Read::read_to_string(&mut file, &mut token).ok()?;
    drop(file);
    let _removed = directory.remove_file(&name, private_fs::Durability::None);
    let token = token.trim().to_owned();
    (!token.is_empty()).then_some(token)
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

/// `count` cryptographically random bytes, as hex.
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

    async fn store(state_dir: &Path) -> AuthStore {
        AuthStore::with_token_dir(
            CoreStore::open_in_memory().await.expect("a store"),
            state_dir,
        )
    }

    fn application(client_id: &str, nonce: &str) -> CreatePairingRequest {
        CreatePairingRequest {
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            roles: vec![ClientRole::Presence],
            client_nonce: nonce.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_code_the_person_reads_is_the_one_the_device_derives() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth
            .create_pairing(&application("phone", "client-nonce-1"))
            .await?;
        let code = auth.pairing_code(&created.pairing_id).await?;
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(
            code,
            derive_pairing_sas(
                &created.pairing_id,
                &created.server_nonce,
                "client-nonce-1",
                None
            ),
            "the pairing id and the two nonces, in that order, are what both sides derive from"
        );
        assert_ne!(
            code,
            derive_pairing_sas(
                &created.pairing_id,
                "client-nonce-1",
                &created.server_nonce,
                None
            ),
            "the two nonces are not interchangeable"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_application_hands_out_nothing() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth
            .create_pairing(&application("phone", "client-nonce-2"))
            .await?;
        let (mut record, revision) = auth.pairing(&created.pairing_id).await?;
        record.expires_at = plus_seconds(Timestamp::now(), -1).to_string();
        auth.store
            .put_record(
                KIND_PAIRINGS,
                &created.pairing_id,
                revision,
                &record,
                &now(),
            )
            .await?;

        assert!(
            auth.approve_pairing(&created.pairing_id).await.is_err(),
            "an application past its time is never approved"
        );
        let polled = auth
            .poll_pairing(&created.pairing_id, &created.secret)
            .await?;
        assert_eq!(polled.status, PairingStatus::Expired);
        assert!(polled.token.is_none());
        assert!(
            take_token(runtime.path(), &created.pairing_id).is_none(),
            "an expired application leaves no token file behind"
        );
        Ok(())
    }

    #[test]
    fn the_guard_keeps_loopback_and_listed_authorities_and_echoes_no_wildcard() {
        let guard = HostGuard::new(
            vec!["my-pc.tailnet.ts.net".to_owned()],
            vec!["https://app.example.com".to_owned()],
        );
        for host in [
            "127.0.0.1:8080",
            "localhost:5173",
            "[::1]:5173",
            "my-pc.tailnet.ts.net",
        ] {
            assert!(guard.accepts_host(host), "`{host}` is this host");
        }
        for host in ["evil.example.com", "0.0.0.0:8080"] {
            assert!(!guard.accepts_host(host), "`{host}` is not this host");
        }
        for origin in ["http://localhost:5173", "https://app.example.com"] {
            assert!(
                guard.accepts_origin(origin),
                "`{origin}` may call this host"
            );
        }
        for origin in ["https://evil.example.com", "http://0.0.0.0:5173"] {
            assert!(!guard.accepts_origin(origin), "`{origin}` may not");
        }
        assert_eq!(
            guard.cors_origin(Some("https://app.example.com")),
            Some("https://app.example.com")
        );
        assert_eq!(guard.cors_origin(Some("https://evil.example.com")), None);
        assert_eq!(guard.cors_origin(None), None);
    }
}
