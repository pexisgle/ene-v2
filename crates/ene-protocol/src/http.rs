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
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use crate::control::{ConnectionRecordView, ErrorPayload, ModelAssignmentEntry};

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    /// Always `"ok"` when the host answers at all.
    pub status: String,
    /// The host's own version.
    pub version: String,
    pub supported_versions: Vec<u32>,
}

/// The error body every refused `/v1/*` request returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorPayload,
}

/// `POST /v1/pairings`: an existing `presence` device issues a short-lived
/// one-time invite code that a new device exchanges for a bearer token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePairingRequest {
    pub roles: Vec<ClientRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `POST /v1/pairings` response: the invite id, the one-time code (shown
/// once and never returned by `GET /v1/pairings`), its granted roles, and
/// its RFC 3339 expiry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePairingResponse {
    pub pairing_id: String,
    pub code: String,
    pub roles: Vec<ClientRole>,
    /// RFC 3339 expiry of the invite.
    pub expires_at: String,
}

/// `POST /v1/pairings/redeem`: a new device exchanges a one-time invite
/// code for a bearer token bound to its `client_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemPairingRequest {
    pub code: String,
    pub client_id: ClientId,
    pub label: String,
}

/// `POST /v1/pairings/redeem` response: the freshly minted device token and
/// the roles bound to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemPairingResponse {
    pub client_id: ClientId,
    pub roles: Vec<ClientRole>,
    pub token: String,
}

/// One active pairing invite returned by `GET /v1/pairings`.
/// The one-time code itself is never echoed here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSummary {
    pub pairing_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub roles: Vec<ClientRole>,
    pub created_at: String,
    pub expires_at: String,
}

/// `GET /v1/pairings`: active pairing invites waiting to be redeemed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingListResponse {
    pub pairings: Vec<PairingSummary>,
}

/// One paired device in `GET /v1/clients`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientSummary {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    /// RFC 3339 when the device was paired.
    pub paired_at: String,
    pub revision: u64,
}

/// `PUT /v1/nodes/{client_id}`: pause or resume one node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetNodeEnabledRequest {
    pub enabled: bool,
    pub revision: u64,
}

/// `GET /v1/settings/host`: the host-wide settings, with the `revision`
/// optimistic locking expects on save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSettingsView {
    /// The IANA timezone schedules and quiet hours are based on.
    pub timezone: String,
    /// Whether the host listens on the LAN directly (default off).
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `PUT /v1/settings/host`: save the host-wide settings. The `revision`
/// must match the current one or the request answers `409`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutHostSettingsRequest {
    pub timezone: String,
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `POST /v1/blobs`: the short-lived id an uploaded binary got.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobUploadResponse {
    pub blob_id: BlobId,
    /// RFC 3339 until when an unreferenced blob is kept.
    pub expires_at: String,
}

/// `PUT /v1/companions/{id}`: create or replace a companion. The id comes
/// from the path; a work-in-progress companion answers `409`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub messages: Vec<ChatMessagePayload>,
    /// Pass as `before` to read the next older page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<MessageId>,
}

/// `PUT /v1/connections/{id}`: save a provider connection and its API key in
/// one request. `settings` holds the values of the provider's declared
/// [`SettingField`](ene_domain::settings::SettingField)s; secret values move
/// to the keychain and are redacted in every view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PutModelAssignmentsRequest {
    pub assignments: Vec<ModelAssignmentEntry>,
}

/// `GET /v1/usage` query parameters: the day range to sum, as RFC 3339 dates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// Whether a cost figure came from the provider or was estimated from a
/// unit price the person entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageCostKind {
    Actual,
    Estimate,
}

/// A cost figure, only present when it is known. An estimate is not a bill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
    pub kind: UsageCostKind,
}

/// One day's usage for one purpose, companion, connection and model. The
/// unit of the counters follows `modality`: tokens for `language` and
/// `embedding`, seconds for `stt`, characters for `tts`. Calls whose provider
/// returned no usage count in `unknown_calls`, never as guessed numbers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageResponse {
    pub rows: Vec<UsageRowView>,
}

/// `PUT /v1/plugins/{id}`: enable or disable a host plugin and save its
/// declarative settings in one request. A plugin is never turned off on the
/// person's behalf; this body is only what the person explicitly saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PutPluginRequest {
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// `POST /v1/plugins/{id}/action`: the generic JSON pass-through to an
/// action a plugin publishes (skill list edits, audit log reads, ...).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginActionRequest {
    pub action: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The plugin's answer to a [`PluginActionRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginActionResponse {
    pub result: serde_json::Value,
}

/// `POST /v1/history/erase`: what was physically erased. Settings-class
/// data (schedules, approval rules, audit logs) is kept; a plugin that
/// failed to erase its conversation-derived data is named, and the request
/// answers with `reason: "partial_erase_failed"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEraseResponse {
    pub erased: bool,
    #[serde(default)]
    pub failed_plugins: Vec<PluginId>,
}

/// `POST /v1/backup`: where to write the online snapshot of the state DB
/// (local authorization only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupRequest {
    pub path: String,
}

/// What `POST /v1/backup` wrote: the path and the size in bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupResponse {
    pub path: String,
    pub bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::types::{ErrorReason, SpeakerKind, Urgency};
    use serde_json::json;

    #[test]
    fn requests_match_the_doc_shape() -> anyhow::Result<()> {
        let send = ChatSendRequest {
            utterance_id: UtteranceId::from("utt_01J"),
            text: "hello".to_owned(),
            companion_id: Some(CompanionId::from("ene")),
            attachments: Vec::new(),
            blob_ids: vec![BlobId::from("blob_1")],
        };
        assert_eq!(
            serde_json::to_value(&send)?,
            json!({
                "utterance_id": "utt_01J",
                "text": "hello",
                "companion_id": "ene",
                "attachments": [],
                "blob_ids": ["blob_1"]
            })
        );

        // A stimulus request flattens its input beside the kind.
        let stimulus = StimulusRequest {
            kind: StimulusKind::PresenceObservation,
            input: StimulusInput {
                urgency: Urgency::DropIfBusy,
                target_companion_id: Some(CompanionId::from("ene")),
                text: Some("エディターに切り替えた".to_owned()),
                blob_ids: Vec::new(),
                local_only: true,
                app: Some("Code".to_owned()),
            },
        };
        let value = serde_json::to_value(&stimulus)?;
        assert_eq!(
            value,
            json!({
                "kind": "presence.observation",
                "urgency": "drop_if_busy",
                "target_companion_id": "ene",
                "text": "エディターに切り替えた",
                "blob_ids": [],
                "local_only": true,
                "app": "Code"
            })
        );
        assert_eq!(serde_json::from_value::<StimulusRequest>(value)?, stimulus);
        Ok(())
    }

    #[test]
    fn a_history_query_defaults_to_the_first_page_of_fifty() -> anyhow::Result<()> {
        let query: HistoryQuery = serde_json::from_value(json!({}))?;
        assert_eq!(query.limit, 50);
        assert_eq!(
            (query.companion_id, query.before, query.after),
            (None, None, None)
        );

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
    fn a_history_response_reuses_the_chat_message_shape() -> anyhow::Result<()> {
        let response = HistoryResponse {
            messages: vec![ChatMessagePayload {
                id: MessageId::from("msg_01J"),
                seq: 42,
                speaker_kind: SpeakerKind::User,
                companion_id: None,
                speaker_name: None,
                turn_id: None,
                cause: None,
                origin_utterance_id: Some(UtteranceId::from("utt_1")),
                origin_client_id: None,
                witness_companion_ids: Vec::new(),
                input: None,
                text: "hello".to_owned(),
                attachments: Vec::new(),
                interrupted: false,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }],
            next_before: Some(MessageId::from("msg_01J")),
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["messages"][0]["speaker_kind"], json!("user"));
        assert_eq!(value["next_before"], json!("msg_01J"));
        assert_eq!(serde_json::from_value::<HistoryResponse>(value)?, response);
        Ok(())
    }

    #[test]
    fn the_pairing_dtos_round_trip_the_invite_code_flow() -> anyhow::Result<()> {
        let request = CreatePairingRequest {
            roles: vec![ClientRole::Presence],
            label: None,
        };
        let value = serde_json::to_value(&request)?;
        assert_eq!(value, json!({ "roles": ["presence"] }));
        assert_eq!(
            serde_json::from_value::<CreatePairingRequest>(value)?,
            request
        );

        let response = CreatePairingResponse {
            pairing_id: "pair_1".to_owned(),
            code: "123456".to_owned(),
            roles: vec![ClientRole::Presence, ClientRole::Node],
            expires_at: "2026-01-01T00:10:00Z".to_owned(),
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["code"], json!("123456"));
        assert_eq!(
            serde_json::from_value::<CreatePairingResponse>(value)?,
            response
        );

        let redeem = RedeemPairingRequest {
            code: "123456".to_owned(),
            client_id: ClientId::from("desk-01"),
            label: "Test PC".to_owned(),
        };
        let value = serde_json::to_value(&redeem)?;
        assert_eq!(
            value,
            json!({
                "code": "123456",
                "client_id": "desk-01",
                "label": "Test PC"
            })
        );
        assert_eq!(
            serde_json::from_value::<RedeemPairingRequest>(value)?,
            redeem
        );

        let redeemed = RedeemPairingResponse {
            client_id: ClientId::from("desk-01"),
            roles: vec![ClientRole::Presence],
            token: "secret-token".to_owned(),
        };
        let value = serde_json::to_value(&redeemed)?;
        assert_eq!(
            serde_json::from_value::<RedeemPairingResponse>(value)?,
            redeemed
        );

        // The summary never echoes the one-time code, and a missing label
        // is skipped rather than serialized as null.
        let summary = PairingSummary {
            pairing_id: "pair_1".to_owned(),
            label: None,
            roles: vec![ClientRole::Presence],
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            expires_at: "2026-01-01T00:10:00Z".to_owned(),
        };
        let value = serde_json::to_value(&summary)?;
        assert_eq!(
            value,
            json!({
                "pairing_id": "pair_1",
                "roles": ["presence"],
                "created_at": "2026-01-01T00:00:00Z",
                "expires_at": "2026-01-01T00:10:00Z"
            })
        );
        assert!(value.get("code").is_none());
        assert_eq!(serde_json::from_value::<PairingSummary>(value)?, summary);
        Ok(())
    }
}
