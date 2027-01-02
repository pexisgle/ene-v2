//! Device tokens and the one-time invite-code pairing flow, per `docs/api.md`
//! sections 2-1 and 2-2.
//!
//! A bearer token is minted from 32 random bytes and never stored: the
//! `clients` table keeps only its SHA-256, so a copied database cannot be
//! replayed as a credential. Pairing is an invite code minted in memory by an
//! existing `presence` device: only its SHA-256 is kept, it is shown once, and
//! the first device to redeem it consumes it — a code never waits on disk and
//! never survives a restart.
//!
//! The transport layers around this store live in the submodules: [`guard`]
//! holds the `Host` / `Origin` rules of `docs/api.md` 2-2, and [`middleware`]
//! the Axum middlewares that enforce them, answer CORS preflights and
//! authenticate the bearer token.

pub mod guard;
pub mod middleware;

pub use guard::HostGuard;

use super::error::{ApiError, ApiResult};
use crate::paths::{DISCOVERY_FILE_NAME, HostDirs};
use ene_domain::id::ClientId;
use ene_domain::types::ClientRole;
use ene_protocol::http::{
    ClientSummary, CreatePairingRequest, CreatePairingResponse, PairingSummary,
    RedeemPairingRequest, RedeemPairingResponse,
};
use ene_store::CoreStore;
use ene_store::clients::NewClient;
use jiff::Timestamp;
use parking_lot::RwLock;
use private_fs::PrivateDir;
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use subtle::ConstantTimeEq;

/// How long a pairing invite stays redeemable: ten minutes.
const PAIRING_TTL_SECONDS: i64 = 600;
/// How many invites may wait at once.
const MAX_PENDING_PAIRINGS: usize = 16;
/// The longest display name a device may declare (`docs/api.md` 3-2).
const MAX_LABEL_CHARS: usize = 256;

/// One invite waiting to be redeemed. Only the SHA-256 of its code is kept:
/// the code itself is shown once, when the invite is created, and is never
/// listed or logged.
#[derive(Clone, Debug)]
struct PendingInvite {
    /// The SHA-256 of the one-time code, never the code itself.
    code_sha256: String,
    /// The name the redeeming device will be shown as, when the invite named
    /// one.
    label: Option<String>,
    /// The roles the redeeming device receives.
    roles: Vec<ClientRole>,
    /// When the invite was created.
    created_at: Timestamp,
    /// When it stops being redeemable.
    expires_at: Timestamp,
}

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
    /// The host's resolved directories: the private `connection.json`.
    dirs: Arc<HostDirs>,
    /// The invite codes waiting to be redeemed, in memory only.
    invites: Arc<RwLock<BTreeMap<String, PendingInvite>>>,
}

impl AuthStore {
    /// The store keeping its discovery file under `dirs` and its invites in
    /// memory.
    pub fn new(store: CoreStore, dirs: &HostDirs) -> Self {
        Self {
            store,
            dirs: Arc::new(dirs.clone()),
            invites: Arc::new(RwLock::new(BTreeMap::new())),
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

    /// Mints a device token directly, for the headless CLI: no invite code is
    /// involved, so the operator running the command is the authorization.
    ///
    /// The host's own client id is refused, so a issued token can never take
    /// this device's local authority.
    pub async fn issue_client(
        &self,
        client_id: &ClientId,
        label: &str,
        roles: &[ClientRole],
    ) -> ApiResult<IssuedToken> {
        ene_domain::id::validate_slug(client_id.as_str())
            .map_err(|error| ApiError::invalid("client_id", error.to_string()))?;
        if client_id.as_str() == super::LOCAL_CLIENT_ID {
            return Err(ApiError::forbidden(
                "the local client id is reserved for this host",
            ));
        }
        let label = label.trim();
        if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
            return Err(ApiError::invalid(
                "label",
                format!("a label of 1 to {MAX_LABEL_CHARS} characters is required"),
            ));
        }
        if roles.is_empty() {
            return Err(ApiError::invalid("roles", "at least one role is required"));
        }
        let issued = self.store_client(client_id, label, roles).await?;
        tracing::info!(client = %client_id, "a device token was issued directly");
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
                PrivateDir::ensure(&self.dirs.runtime)
                    .map_err(|error| error.to_string())?
                    .write_atomic_durable(DISCOVERY_FILE_NAME, &bytes)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = written {
            tracing::warn!(
                path = %self.dirs.runtime.display(),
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

    /// Issues a one-time invite code a new device will redeem for a token.
    ///
    /// The code is returned exactly once, here: only its SHA-256 is kept, so
    /// neither `GET /v1/pairings` nor a copied database can replay it. The
    /// host's own client id plays no part: the redeeming device names itself.
    pub fn create_pairing(
        &self,
        request: &CreatePairingRequest,
    ) -> ApiResult<CreatePairingResponse> {
        if request.roles.is_empty() {
            return Err(ApiError::invalid("roles", "at least one role is required"));
        }
        let label = match &request.label {
            Some(label) => {
                let label = label.trim();
                if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
                    return Err(ApiError::invalid(
                        "label",
                        format!("a label of 1 to {MAX_LABEL_CHARS} characters is required"),
                    ));
                }
                Some(label.to_owned())
            }
            None => None,
        };
        let created = Timestamp::now();
        let mut invites = self.invites.write();
        invites.retain(|_, invite| invite.expires_at > created);
        if invites.len() >= MAX_PENDING_PAIRINGS {
            return Err(ApiError::rate_limited(format!(
                "{MAX_PENDING_PAIRINGS} pairing invites already wait; cancel one or let it expire first"
            )));
        }
        let pairing_id = format!("pair_{}", random_hex(8)?);
        let code = random_hex(16)?;
        let expires_at = plus_seconds(created, PAIRING_TTL_SECONDS);
        invites.insert(
            pairing_id.clone(),
            PendingInvite {
                code_sha256: token_hash(&code),
                label,
                roles: request.roles.clone(),
                created_at: created,
                expires_at,
            },
        );
        drop(invites);
        tracing::info!(pairing = %pairing_id, "a pairing invite was issued");
        Ok(CreatePairingResponse {
            pairing_id,
            code,
            roles: request.roles.clone(),
            expires_at: expires_at.to_string(),
        })
    }

    /// Redeems a one-time invite code for a bearer token bound to the
    /// request's `client_id`.
    ///
    /// The invite is consumed under the write lock, before any await, so a
    /// code redeems exactly once even when two devices race. The host's own
    /// client id is refused, so a paired device can never take this device's
    /// local authority.
    pub async fn redeem_pairing(
        &self,
        request: &RedeemPairingRequest,
    ) -> ApiResult<RedeemPairingResponse> {
        let code = request.code.trim();
        if code.is_empty() {
            return Err(ApiError::invalid("code", "an invite code is required"));
        }
        ene_domain::id::validate_slug(request.client_id.as_str())
            .map_err(|error| ApiError::invalid("client_id", error.to_string()))?;
        if request.client_id.as_str() == super::LOCAL_CLIENT_ID {
            return Err(ApiError::forbidden(
                "the local client id is reserved for this host",
            ));
        }
        let label = request.label.trim();
        if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
            return Err(ApiError::invalid(
                "label",
                format!("a label of 1 to {MAX_LABEL_CHARS} characters is required"),
            ));
        }
        // The lock is released before the store write below: the invite is
        // consumed here, in memory, exactly once.
        let redeemed = {
            let mut invites = self.invites.write();
            let now = Timestamp::now();
            invites.retain(|_, invite| invite.expires_at > now);
            let offered = token_hash(code);
            // Every waiting invite is compared in constant time, so the answer
            // reveals neither which code matched nor how many invites wait.
            let mut matched: Option<String> = None;
            for (pairing_id, invite) in invites.iter() {
                if bool::from(offered.as_bytes().ct_eq(invite.code_sha256.as_bytes())) {
                    matched = Some(pairing_id.clone());
                }
            }
            matched.and_then(|pairing_id| {
                invites
                    .remove(&pairing_id)
                    .map(|invite| (pairing_id, invite))
            })
        };
        let Some((pairing_id, invite)) = redeemed else {
            return Err(ApiError::unauthorized(
                "that invite code is not valid for this host",
            ));
        };
        let issued = self
            .store_client(&request.client_id, label, &invite.roles)
            .await?;
        tracing::info!(pairing = %pairing_id, client = %request.client_id, "an invite was redeemed");
        Ok(RedeemPairingResponse {
            client_id: issued.client_id,
            roles: issued.roles,
            token: issued.token,
        })
    }

    /// Every invite still waiting to be redeemed, oldest first. The one-time
    /// codes are never echoed: only their hashes are kept.
    pub fn list_pairings(&self) -> Vec<PairingSummary> {
        let mut invites = self.invites.write();
        let now = Timestamp::now();
        invites.retain(|_, invite| invite.expires_at > now);
        let mut waiting: Vec<(&String, &PendingInvite)> = invites.iter().collect();
        waiting.sort_by(|(id_a, a), (id_b, b)| {
            a.created_at.cmp(&b.created_at).then_with(|| id_a.cmp(id_b))
        });
        waiting
            .into_iter()
            .map(|(pairing_id, invite)| PairingSummary {
                pairing_id: pairing_id.clone(),
                label: invite.label.clone(),
                roles: invite.roles.clone(),
                created_at: invite.created_at.to_string(),
                expires_at: invite.expires_at.to_string(),
            })
            .collect()
    }

    /// Cancels an invite; cancelling one that is gone is not an error.
    pub fn cancel_pairing(&self, pairing_id: &str) {
        let mut invites = self.invites.write();
        let now = Timestamp::now();
        invites.retain(|_, invite| invite.expires_at > now);
        if invites.remove(pairing_id).is_some() {
            tracing::info!(pairing = %pairing_id, "a pairing invite was cancelled");
        }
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
}

/// The SHA-256 of a token or invite code, as lowercase hex.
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    async fn store(state_dir: &std::path::Path) -> AuthStore {
        AuthStore::new(
            CoreStore::open_in_memory().await.expect("a store"),
            &HostDirs::from_state(state_dir),
        )
    }

    fn invite(roles: Vec<ClientRole>) -> CreatePairingRequest {
        CreatePairingRequest { roles, label: None }
    }

    fn redeem(code: &str, client_id: &str) -> RedeemPairingRequest {
        RedeemPairingRequest {
            code: code.to_owned(),
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
        }
    }

    #[tokio::test]
    async fn an_invite_code_redeems_exactly_once() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth.create_pairing(&invite(vec![ClientRole::Presence]))?;
        let issued = auth.redeem_pairing(&redeem(&created.code, "phone")).await?;
        assert_eq!(issued.client_id.as_str(), "phone");
        assert_eq!(issued.roles, vec![ClientRole::Presence]);
        let principal = auth
            .authenticate_bearer(&issued.token)
            .await
            .expect("the redeemed token authenticates");
        assert_eq!(principal.client_id.as_str(), "phone");

        let second = auth.redeem_pairing(&redeem(&created.code, "phone")).await;
        assert!(
            matches!(second, Err(ref error) if error.status == StatusCode::UNAUTHORIZED),
            "a redeemed code is never accepted twice: {second:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_invite_cannot_be_redeemed() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth.create_pairing(&invite(vec![ClientRole::Presence]))?;
        {
            let mut invites = auth.invites.write();
            let waiting = invites
                .get_mut(&created.pairing_id)
                .expect("the invite waits");
            waiting.expires_at = plus_seconds(Timestamp::now(), -1);
        }
        let redeemed = auth.redeem_pairing(&redeem(&created.code, "phone")).await;
        assert!(
            matches!(redeemed, Err(ref error) if error.status == StatusCode::UNAUTHORIZED),
            "an expired invite hands out nothing: {redeemed:?}"
        );
        assert!(
            auth.list_pairings().is_empty(),
            "the expired invite is pruned from the list"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_invite_cannot_be_redeemed() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth.create_pairing(&invite(vec![ClientRole::Presence]))?;
        auth.cancel_pairing(&created.pairing_id);
        assert!(
            auth.list_pairings().is_empty(),
            "a cancelled invite is not listed"
        );
        let redeemed = auth.redeem_pairing(&redeem(&created.code, "phone")).await;
        assert!(
            matches!(redeemed, Err(ref error) if error.status == StatusCode::UNAUTHORIZED),
            "a cancelled invite hands out nothing: {redeemed:?}"
        );
        // Cancelling an unknown id is a no-op.
        auth.cancel_pairing("pair_gone");
        Ok(())
    }

    #[tokio::test]
    async fn the_local_client_id_is_never_issued() -> ApiResult<()> {
        let runtime = tempfile::tempdir().expect("a runtime folder");
        let auth = store(runtime.path()).await;
        let created = auth.create_pairing(&invite(vec![ClientRole::Presence]))?;
        let redeemed = auth
            .redeem_pairing(&redeem(&created.code, crate::server::LOCAL_CLIENT_ID))
            .await;
        assert!(
            matches!(redeemed, Err(ref error) if error.status == StatusCode::FORBIDDEN),
            "the local client id is reserved: {redeemed:?}"
        );
        let issued = auth
            .issue_client(
                &ClientId::from(crate::server::LOCAL_CLIENT_ID),
                "Impostor",
                &[ClientRole::Presence],
            )
            .await;
        assert!(
            matches!(issued, Err(ref error) if error.status == StatusCode::FORBIDDEN),
            "direct issuance refuses the local client id too: {issued:?}"
        );
        Ok(())
    }
}
