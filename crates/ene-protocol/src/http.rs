//! The HTTP `/v1/*` DTOs, per `docs/api.md` section 5.
//!
//! Bodies that update saved state carry a `revision` for optimistic locking
//! (new entities are created at `0`; a mismatch answers `409` with
//! `reason: "changed_elsewhere"`). Deletes are idempotent. Timestamps are
//! RFC 3339 strings. Types shared with the Control WS `state.*` frames —
//! [`ConnectionRecordView`], [`ModelAssignmentEntry`], [`ErrorPayload`] and
//! [`ChatMessagePayload`] — are defined once in [`crate::control`] and reused
//! here, so both transports name one type.

use crate::control::{ChatMessagePayload, StimulusInput};
use ene_domain::id::{
    BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, UtteranceId,
};
use ene_domain::safety::{Attachment, StimulusKind};
use ene_domain::types::{ClientRole, Modality, Profile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub use crate::control::{ConnectionRecordView, ErrorPayload, ModelAssignmentEntry};

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HealthResponse {
    /// Always `"ok"` when the host answers at all.
    pub status: String,
    /// The host's own version.
    pub version: String,
    pub supported_versions: Vec<u32>,
}

/// The error body every refused `/v1/*` request returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorResponse {
    pub error: ErrorPayload,
}

/// `POST /v1/pairings`: a device asks for a token bound to its `client_id`.
/// `client_nonce` is the device's half of the SAS material; the host answers
/// with its own `server_nonce` and never sends the verification code itself
/// (`docs/api.md` sections 2-1, 2-2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreatePairingRequest {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    pub client_nonce: String,
}

/// What a pairing application hands back: the id to poll, the server's half
/// of the SAS material, and the secret the poll authenticates with. The
/// verification code itself is never sent over HTTP: both sides derive it
/// locally with [`derive_pairing_sas`]. The application expires after ten
/// minutes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreatePairingResponse {
    pub pairing_id: String,
    pub server_nonce: String,
    pub secret: String,
    /// RFC 3339 expiry of the application.
    pub expires_at: String,
}

/// Derives the 6-digit SAS both sides of a pairing show on their screens
/// (`docs/api.md` sections 2-1, 2-2). Pure and deterministic: the same
/// inputs always give the same code, and any change to `pairing_id`,
/// `server_nonce`, `client_nonce` or the observed TLS certificate DER
/// changes it, so a certificate swapped in transit makes the two screens
/// disagree. The code is never transmitted; each side computes it locally.
pub fn derive_pairing_sas(
    pairing_id: &str,
    server_nonce: &str,
    client_nonce: &str,
    tls_cert_der: Option<&[u8]>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ene-pairing-sas-v1\0");
    hasher.update(pairing_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(server_nonce.as_bytes());
    hasher.update(b"\0");
    hasher.update(client_nonce.as_bytes());
    if let Some(der) = tls_cert_der {
        hasher.update(b"\0");
        hasher.update(der);
    }
    let digest = hasher.finalize();
    let value = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{value:06}")
}

/// Where a pairing application stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PairingStatus {
    Pending,
    Approved,
    /// The token was already handed out; polling again returns nothing.
    Consumed,
    Expired,
    Cancelled,
}

/// `GET /v1/pairings/{id}`: the application status and, once approved and
/// only once, the token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PairingPollResponse {
    pub status: PairingStatus,
    #[serde(default)]
    pub roles: Vec<ClientRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// One active pairing application returned by `GET /v1/pairings`, including
/// the host's locally derived SAS verification code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PairingSummary {
    pub pairing_id: String,
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    /// The 6-digit SAS code derived locally by the host.
    pub sas_code: String,
    pub status: PairingStatus,
    pub created_at: String,
    pub expires_at: String,
}

/// `GET /v1/pairings`: active pairing applications waiting for approval or
/// collection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PairingListResponse {
    pub pairings: Vec<PairingSummary>,
}

/// One paired device in `GET /v1/clients`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientSummary {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    /// RFC 3339 when the device was paired.
    pub paired_at: String,
    pub revision: u64,
}

/// `PUT /v1/nodes/{client_id}`: pause or resume a node's tool publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SetNodeEnabledRequest {
    pub enabled: bool,
    pub revision: u64,
}

/// `GET /v1/settings/host`: the host-wide settings, with the `revision`
/// optimistic locking expects on save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostSettingsView {
    /// The IANA timezone schedules and quiet hours are based on.
    pub timezone: String,
    /// Whether the host listens on the LAN directly (default off).
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `PUT /v1/settings/host`: save the host-wide settings. The `revision`
/// must match the current one or the request answers `409`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PutHostSettingsRequest {
    pub timezone: String,
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `POST /v1/blobs`: the short-lived id an uploaded binary got.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlobUploadResponse {
    pub blob_id: BlobId,
    /// RFC 3339 until when an unreferenced blob is kept.
    pub expires_at: String,
}

/// `PUT /v1/companions/{id}`: create or replace a companion. The id comes
/// from the path; a work-in-progress companion answers `409`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PutCompanionRequest {
    pub profile: Profile,
    /// The SHA-256 id of an avatar registered through `PUT /v1/avatars`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_sha256: Option<String>,
    pub revision: u64,
}

/// `POST /v1/chat/send`: a typed sentence. `utterance_id` is the id the
/// client made for it; every turn of the sentence carries it as
/// `origin_utterance_id`, and a resend is accepted once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatSendRequest {
    pub utterance_id: UtteranceId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
}

/// `POST /v1/stimuli`: a touch or an observation. The body is a `node.event`
/// payload plus the kind, which the route checks against the entrance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StimulusRequest {
    pub kind: StimulusKind,
    #[serde(flatten)]
    pub input: StimulusInput,
}

/// The default page size of `GET /v1/history`.
fn default_history_limit() -> u32 {
    50
}

/// `GET /v1/history` query parameters. With `companion_id`, the companion's
/// continuous timeline; without, the user-view master log. `before` /
/// `after` page by message id, so a resumed client can fill the gap since
/// its last known message without gaps or duplicates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<MessageId>,
    #[serde(default = "default_history_limit")]
    pub limit: u32,
}

/// One page of history, in the same normalized shape as the live
/// `chat.message` frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryResponse {
    pub messages: Vec<ChatMessagePayload>,
    /// Pass as `before` to read the next older page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<MessageId>,
}

/// `POST /v1/interactions/{id}/answer`: answer a confirmation card.
/// `escalate_to_user` marks a companion answer that escalates the
/// confirmation to the person instead of resolving it (`docs/api.md`
/// section 3-6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InteractionAnswerRequest {
    pub choice_id: String,
    #[serde(default)]
    pub escalate_to_user: bool,
}

/// `PUT /v1/connections/{id}`: save a provider connection and its API key in
/// one request. `settings` holds the values of the provider's declared
/// [`SettingField`](ene_domain::settings::SettingField)s; secret values move
/// to the keychain and are redacted in every view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PutConnectionRequest {
    pub display_name: String,
    pub provider: PluginId,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// `PUT /v1/models/assignments`: replace the whole set of model assignments
/// (the defaults and each plugin-declared slot). Every entry carries its own
/// `revision`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PutModelAssignmentsRequest {
    pub assignments: Vec<ModelAssignmentEntry>,
}

/// `GET /v1/usage` query parameters: the day range to sum, as RFC 3339 dates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// Whether a cost figure came from the provider or was estimated from a
/// unit price the person entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageCostKind {
    Actual,
    Estimate,
}

/// A cost figure, only present when it is known. An estimate is not a bill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
    pub kind: UsageCostKind,
}

/// One day's usage for one purpose, companion, connection and model. The
/// unit of the counters follows `modality`: tokens for `language` and
/// `embedding`, seconds for `stt`, characters for `tts`. Calls whose provider
/// returned no usage count in `unknown_calls`, never as guessed numbers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageRowView {
    /// The day, as `YYYY-MM-DD`.
    pub date: String,
    /// The usage slot: `dialogue`, `decision`, or a plugin-declared slot.
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    pub connection_id: ConnectionId,
    pub model: String,
    pub modality: Modality,
    pub input_units: u64,
    pub cached_units: u64,
    pub output_units: u64,
    pub unknown_calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<UsageCost>,
}

/// `GET /v1/usage`: the summed rows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageResponse {
    pub rows: Vec<UsageRowView>,
}

/// `PUT /v1/plugins/{id}`: enable or disable a host plugin and save its
/// declarative settings in one request. A plugin is never turned off on the
/// person's behalf; this body is only what the person explicitly saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PutPluginRequest {
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// `POST /v1/plugins/{id}/action`: the generic JSON pass-through to an
/// action a plugin publishes (skill list edits, audit log reads, ...).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginActionRequest {
    pub action: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The plugin's answer to a [`PluginActionRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginActionResponse {
    pub result: serde_json::Value,
}

/// `POST /v1/history/erase`: what was physically erased. Settings-class
/// data (schedules, approval rules, audit logs) is kept; a plugin that
/// failed to erase its conversation-derived data is named, and the request
/// answers with `reason: "partial_erase_failed"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HistoryEraseResponse {
    pub erased: bool,
    #[serde(default)]
    pub failed_plugins: Vec<PluginId>,
}

/// `POST /v1/backup`: where to write the online snapshot of the state DB
/// (local authorization only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupRequest {
    pub path: String,
}

/// What `POST /v1/backup` wrote: the path and the size in bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupResponse {
    pub path: String,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::types::ErrorReason;
    use serde_json::json;

    #[test]
    fn the_error_body_matches_the_doc_shape() -> anyhow::Result<()> {
        let body = ErrorResponse {
            error: ErrorPayload {
                reason: ErrorReason::ChangedElsewhere,
                message: "setting revision mismatch".to_owned(),
                field: Some("endpoint".to_owned()),
                supported_versions: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&body)?,
            json!({
                "error": {
                    "reason": "changed_elsewhere",
                    "message": "setting revision mismatch",
                    "field": "endpoint"
                }
            })
        );
        Ok(())
    }

    #[test]
    fn history_query_defaults_and_round_trips() -> anyhow::Result<()> {
        let query: HistoryQuery = serde_json::from_value(json!({}))?;
        assert_eq!(query.limit, 50);
        assert_eq!(query.companion_id, None);
        assert_eq!(query.before, None);
        assert_eq!(query.after, None);

        let query: HistoryQuery = serde_json::from_value(json!({
            "companion_id": "ene",
            "after": "msg_01J",
            "limit": 10
        }))?;
        assert_eq!(query.companion_id, Some(CompanionId::from("ene")));
        assert_eq!(query.after, Some(MessageId::from("msg_01J")));
        assert_eq!(query.limit, 10);
        Ok(())
    }

    #[test]
    fn chat_send_carries_the_utterance_id_the_client_made() -> anyhow::Result<()> {
        let request = ChatSendRequest {
            utterance_id: UtteranceId::from("utt_01J"),
            text: "hello".to_owned(),
            companion_id: Some(CompanionId::from("ene")),
            attachments: Vec::new(),
            blob_ids: vec![BlobId::from("blob_1")],
        };
        let value = serde_json::to_value(&request)?;
        assert_eq!(
            value,
            json!({
                "utterance_id": "utt_01J",
                "text": "hello",
                "companion_id": "ene",
                "attachments": [],
                "blob_ids": ["blob_1"]
            })
        );
        let parsed: ChatSendRequest = serde_json::from_value(value)?;
        assert_eq!(parsed, request);
        Ok(())
    }

    #[test]
    fn a_stimulus_request_flattens_the_input_beside_its_kind() -> anyhow::Result<()> {
        let request = StimulusRequest {
            kind: StimulusKind::PresenceObservation,
            input: StimulusInput {
                urgency: ene_domain::types::Urgency::DropIfBusy,
                target_companion_id: Some(CompanionId::from("ene")),
                text: Some("エディターに切り替えた".to_owned()),
                watch_ids: Vec::new(),
                blob_ids: Vec::new(),
                local_only: true,
                app: Some("Code".to_owned()),
            },
        };
        let value = serde_json::to_value(&request)?;
        assert_eq!(
            value,
            json!({
                "kind": "presence.observation",
                "urgency": "drop_if_busy",
                "target_companion_id": "ene",
                "text": "エディターに切り替えた",
                "watch_ids": [],
                "blob_ids": [],
                "local_only": true,
                "app": "Code"
            })
        );
        let parsed: StimulusRequest = serde_json::from_value(value)?;
        assert_eq!(parsed, request);
        Ok(())
    }

    #[test]
    fn pairing_statuses_use_snake_case_names() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::to_value(PairingStatus::Pending)?,
            json!("pending")
        );
        assert_eq!(
            serde_json::to_value(PairingStatus::Consumed)?,
            json!("consumed")
        );
        let poll = PairingPollResponse {
            status: PairingStatus::Approved,
            roles: vec![ClientRole::Presence],
            token: Some("token".to_owned()),
            expires_at: None,
        };
        assert_eq!(
            serde_json::to_value(&poll)?,
            json!({
                "status": "approved",
                "roles": ["presence"],
                "token": "token"
            })
        );
        Ok(())
    }

    #[test]
    fn usage_rows_distinguish_actual_costs_from_estimates() -> anyhow::Result<()> {
        let row = UsageRowView {
            date: "2026-01-01".to_owned(),
            purpose: "dialogue".to_owned(),
            companion_id: Some(CompanionId::from("ene")),
            connection_id: ConnectionId::from("conn_1"),
            model: "some-model".to_owned(),
            modality: Modality::Language,
            input_units: 100,
            cached_units: 40,
            output_units: 20,
            unknown_calls: 1,
            cost: Some(UsageCost {
                amount: 0.01,
                currency: "USD".to_owned(),
                kind: UsageCostKind::Estimate,
            }),
        };
        let value = serde_json::to_value(&row)?;
        assert_eq!(value["modality"], json!("language"));
        assert_eq!(value["cost"]["kind"], json!("estimate"));
        let parsed: UsageRowView = serde_json::from_value(value)?;
        assert_eq!(parsed, row);
        Ok(())
    }

    #[test]
    fn history_responses_reuse_the_chat_message_shape() -> anyhow::Result<()> {
        let response = HistoryResponse {
            messages: vec![ChatMessagePayload {
                id: MessageId::from("msg_01J"),
                seq: 42,
                speaker_kind: ene_domain::types::SpeakerKind::User,
                companion_id: None,
                speaker_name: None,
                turn_id: None,
                cause: None,
                origin_utterance_id: Some(UtteranceId::from("utt_1")),
                origin_client_id: Some(ClientId::from("desk-main-01")),
                witness_companion_ids: vec![CompanionId::from("ene")],
                input: Some(crate::control::MessageInput::Typed),
                text: "hello".to_owned(),
                attachments: Vec::new(),
                interrupted: false,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }],
            next_before: Some(MessageId::from("msg_01J")),
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["messages"][0]["speaker_kind"], json!("user"));
        assert_eq!(value["messages"][0]["seq"], json!(42));
        assert_eq!(value["next_before"], json!("msg_01J"));
        let parsed: HistoryResponse = serde_json::from_value(value)?;
        assert_eq!(parsed, response);
        Ok(())
    }

    #[test]
    fn the_pairing_sas_is_six_digits_and_deterministic() {
        let sas = derive_pairing_sas("pair_1", "server-nonce", "client-nonce", None);
        assert_eq!(sas.len(), 6);
        assert!(sas.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            sas,
            derive_pairing_sas("pair_1", "server-nonce", "client-nonce", None)
        );
    }

    #[test]
    fn the_pairing_sas_changes_with_every_input() {
        let base = derive_pairing_sas("pair_1", "server-nonce", "client-nonce", None);
        for changed in [
            derive_pairing_sas("pair_2", "server-nonce", "client-nonce", None),
            derive_pairing_sas("pair_1", "other-server", "client-nonce", None),
            derive_pairing_sas("pair_1", "server-nonce", "other-client", None),
            derive_pairing_sas("pair_1", "server-nonce", "client-nonce", Some(b"cert-der")),
            derive_pairing_sas("pair_1", "server-nonce", "client-nonce", Some(b"other-der")),
        ] {
            assert_ne!(base, changed, "SAS ignored a changed input");
            assert_eq!(changed.len(), 6);
            assert!(changed.bytes().all(|b| b.is_ascii_digit()));
        }
        // The certificate is optional material: its presence changes the code.
        assert_ne!(
            derive_pairing_sas("pair_1", "server-nonce", "client-nonce", Some(b"cert-der")),
            derive_pairing_sas("pair_1", "server-nonce", "client-nonce", None)
        );
    }

    #[test]
    fn the_pairing_dtos_carry_the_nonces_not_the_code() -> anyhow::Result<()> {
        let request = CreatePairingRequest {
            client_id: ClientId::from("desk-main-01"),
            label: "My Windows PC".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "client-nonce".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&request)?,
            json!({
                "client_id": "desk-main-01",
                "label": "My Windows PC",
                "roles": ["presence"],
                "client_nonce": "client-nonce"
            })
        );
        let response = CreatePairingResponse {
            pairing_id: "pair_1".to_owned(),
            server_nonce: "server-nonce".to_owned(),
            secret: "secret".to_owned(),
            expires_at: "2026-01-01T00:10:00Z".to_owned(),
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(
            value,
            json!({
                "pairing_id": "pair_1",
                "server_nonce": "server-nonce",
                "secret": "secret",
                "expires_at": "2026-01-01T00:10:00Z"
            })
        );
        assert!(value.get("code").is_none());
        let parsed: CreatePairingResponse = serde_json::from_value(value)?;
        assert_eq!(parsed, response);
        Ok(())
    }

    #[test]
    fn interaction_answers_default_escalation_to_false() -> anyhow::Result<()> {
        let answer: InteractionAnswerRequest = serde_json::from_value(json!({
            "choice_id": "allow_once"
        }))?;
        assert!(!answer.escalate_to_user);
        let escalated: InteractionAnswerRequest = serde_json::from_value(json!({
            "choice_id": "allow_once",
            "escalate_to_user": true
        }))?;
        assert!(escalated.escalate_to_user);
        Ok(())
    }
}
