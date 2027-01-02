//! The HTTP `/v1/*` DTOs, per `docs/api.md` section 5.
//!
//! Bodies that update saved state carry a `revision` for optimistic locking
//! (new entities are created at `0`; a mismatch answers `409` with
//! `reason: "changed_elsewhere"`). Deletes are idempotent. Timestamps are
//! RFC 3339 strings. Types shared with the Control WS `state.*` frames —
//! [`ConnectionRecordView`], [`ModelAssignmentEntry`], [`ErrorPayload`] and
//! [`ChatMessagePayload`] — are defined once in [`crate::control`] and reused
//! here, so both transports name one type.

use crate::control::{ChatMessagePayload, NodeState, PluginSettingsView, StimulusInput};
use ene_domain::id::{
    BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, UtteranceId,
};
use ene_domain::safety::{Attachment, StimulusKind};
use ene_domain::types::{ClientRole, Modality, Profile};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::{IntoParams, ToSchema};

pub use crate::control::{ConnectionRecordView, ErrorPayload, ModelAssignmentEntry};
pub use ene_domain::resources::*;
pub use ene_domain::types::ProviderModelInfo;

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    /// Always `"ok"` when the host answers at all.
    pub status: String,
    /// The host's own version.
    pub version: String,
    pub supported_versions: Vec<u32>,
}

/// The error body every refused `/v1/*` request returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ErrorResponse {
    pub error: ErrorPayload,
}

/// `POST /v1/pairings`: an existing `presence` device issues a short-lived
/// one-time invite code that a new device exchanges for a bearer token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatePairingRequest {
    pub roles: Vec<ClientRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `POST /v1/pairings` response: the invite id, the one-time code (shown
/// once and never returned by `GET /v1/pairings`), its granted roles, and
/// its RFC 3339 expiry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatePairingResponse {
    pub pairing_id: String,
    pub code: String,
    pub roles: Vec<ClientRole>,
    /// RFC 3339 expiry of the invite.
    pub expires_at: String,
}

/// `POST /v1/pairings/redeem`: a new device exchanges a one-time invite
/// code for a bearer token bound to its `client_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RedeemPairingRequest {
    pub code: String,
    pub client_id: ClientId,
    pub label: String,
}

/// `POST /v1/pairings/redeem` response: the freshly minted device token and
/// the roles bound to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RedeemPairingResponse {
    pub client_id: ClientId,
    pub roles: Vec<ClientRole>,
    pub token: String,
}

/// One active pairing invite returned by `GET /v1/pairings`.
/// The one-time code itself is never echoed here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PairingSummary {
    pub pairing_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub roles: Vec<ClientRole>,
    pub created_at: String,
    pub expires_at: String,
}

/// `GET /v1/pairings`: active pairing invites waiting to be redeemed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PairingListResponse {
    pub pairings: Vec<PairingSummary>,
}

/// One paired device in `GET /v1/clients`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClientSummary {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    /// RFC 3339 when the device was paired.
    pub paired_at: String,
    pub revision: u64,
}

/// `PUT /v1/nodes/{client_id}`: pause or resume one node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetNodeEnabledRequest {
    pub enabled: bool,
    pub revision: u64,
}

/// `GET /v1/clients`: every paired device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClientListResponse {
    pub clients: Vec<ClientSummary>,
}

/// `GET /v1/nodes`: every paired node and whether it may take calls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NodeListResponse {
    pub nodes: Vec<NodeState>,
}

/// `GET /v1/settings/host`: the host-wide settings, with the `revision`
/// optimistic locking expects on save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HostSettingsView {
    /// The IANA timezone schedules and quiet hours are based on.
    pub timezone: String,
    /// Whether the host listens on the LAN directly (default off).
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `PUT /v1/settings/host`: save the host-wide settings. The `revision`
/// must match the current one or the request answers `409`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutHostSettingsRequest {
    pub timezone: String,
    pub lan_direct_enabled: bool,
    pub revision: u64,
}

/// `POST /v1/blobs`: the short-lived id an uploaded binary got.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BlobUploadResponse {
    pub blob_id: BlobId,
    /// RFC 3339 until when an unreferenced blob is kept.
    pub expires_at: String,
}

/// `PUT /v1/avatars/{sha256}`: the content hash an avatar was stored under.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutAvatarResponse {
    pub sha256: String,
}

/// `PUT /v1/companions/{id}`: create or replace a companion. The id comes
/// from the path; a work-in-progress companion answers `409`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PutCompanionRequest {
    pub profile: Profile,
    /// The SHA-256 id of an avatar registered through `PUT /v1/avatars`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_sha256: Option<String>,
    pub revision: u64,
}

/// What `DELETE /v1/companions/{id}?shared_messages=...` does with the
/// messages shared between companions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SharedMessagesAction {
    /// Delete the shared messages along with the companion.
    Delete,
}

/// `DELETE /v1/companions/{id}` query parameters.
///
/// `shared_messages` stays a plain string on the wire so unknown values (such
/// as `keep`) keep their old meaning; OpenAPI documents the known action.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteCompanionQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[param(value_type = Option<SharedMessagesAction>)]
    pub shared_messages: Option<String>,
}

impl DeleteCompanionQuery {
    /// Whether the caller asked to delete the shared messages too. Any other
    /// value, including an absent one, keeps them.
    pub fn deletes_shared(&self) -> bool {
        self.shared_messages.as_deref() == Some("delete")
    }
}

/// `POST /v1/chat/send`: a typed sentence. `utterance_id` is the id the
/// client made for it; every turn of the sentence carries it as
/// `origin_utterance_id`, and a resend is accepted once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PutModelAssignmentsRequest {
    pub assignments: Vec<ModelAssignmentEntry>,
}

/// `GET /v1/connections/{id}/models`: the models one provider connection
/// offers, as the settings screen lists them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ProviderModelsResponse {
    pub models: Vec<ProviderModelInfo>,
}

/// `GET /v1/usage` query parameters: the day range to sum, as RFC 3339 dates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(default)]
pub struct UsageQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// Whether a cost figure came from the provider or was estimated from a
/// unit price the person entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageCostKind {
    Actual,
    Estimate,
}

/// A cost figure, only present when it is known. An estimate is not a bill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
    pub kind: UsageCostKind,
}

/// One day's usage for one purpose, companion, connection and model. The
/// unit of the counters follows `modality`: tokens for `language` and
/// `embedding`, seconds for `stt`, characters for `tts`. Calls whose provider
/// returned no usage count in `unknown_calls`, never as guessed numbers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct UsageResponse {
    pub rows: Vec<UsageRowView>,
}

/// `PUT /v1/plugins/{id}`: enable or disable a host plugin and save its
/// declarative settings in one request. A plugin is never turned off on the
/// person's behalf; this body is only what the person explicitly saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PutPluginRequest {
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// `POST /v1/plugins/{id}/action`: the generic JSON pass-through to an
/// action a plugin publishes (skill list edits, audit log reads, ...).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginActionRequest {
    pub action: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// The plugin's answer to a [`PluginActionRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginActionResponse {
    pub result: serde_json::Value,
}

/// `GET /v1/plugins`: every host plugin with its saved state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginListResponse {
    pub plugins: Vec<PluginSettingsView>,
}

/// `DELETE /v1/plugins/{id}/data` query parameters: whose data to erase.
/// Absent means every companion's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ErasePluginDataQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
}

/// `POST /v1/history/erase`: whose history to erase. Absent means every
/// companion's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HistoryEraseRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
}

/// `POST /v1/history/erase`: what was physically erased. Settings-class
/// data (schedules, approval rules, audit logs) is kept; a plugin that
/// failed to erase its conversation-derived data is named, and the request
/// answers with `reason: "partial_erase_failed"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HistoryEraseResponse {
    pub erased: bool,
    #[serde(default)]
    pub failed_plugins: Vec<PluginId>,
}

/// `POST /v1/backup`: where to write the online snapshot of the state DB
/// (local authorization only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupRequest {
    pub path: String,
}

/// What `POST /v1/backup` wrote: the path and the size in bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupResponse {
    pub path: String,
    pub bytes: u64,
}

// The typed bodies of the standard resource routes (`/v1/memories`,
// `/v1/mind`, `/v1/skills`, `/v1/schedules`). They omit the ids the path
// already supplies, so an HTTP client does not duplicate path parameters;
// each `into_*` conversion builds the full [`ene_domain::resources`] request
// the capability-providing plugin receives.

/// `PUT /v1/memories/{id}`: edit one memory or premise memo. Absent fields
/// stay unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PutMemoryRequest {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub importance: Option<f64>,
    /// The revision the edit is based on (optimistic lock).
    #[serde(default)]
    pub base_revision: Option<u64>,
}

impl PutMemoryRequest {
    /// The `memory.update` request for the path's `id`.
    pub fn into_update(self, id: String) -> MemoryUpdateRequest {
        MemoryUpdateRequest {
            id,
            text: self.text,
            importance: self.importance,
            base_revision: self.base_revision,
        }
    }
}

/// `PUT /v1/mind/{companion_id}`: update the companion's `Mind`. Absent areas
/// stay unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutMindRequest {
    #[serde(default)]
    pub emotion: Option<String>,
    #[serde(default)]
    pub relationship: Option<String>,
    #[serde(default)]
    pub tendency: Option<String>,
    #[serde(default)]
    pub interest: Option<String>,
    /// The revision the update is based on (optimistic lock).
    pub base_revision: u64,
}

impl PutMindRequest {
    /// The `mind.update` request for the path's `companion_id`.
    pub fn into_update(self, companion_id: CompanionId) -> MindUpdateRequest {
        MindUpdateRequest {
            companion_id,
            emotion: self.emotion,
            relationship: self.relationship,
            tendency: self.tendency,
            interest: self.interest,
            base_revision: self.base_revision,
        }
    }
}

/// `PUT /v1/skills/{name}`: create or overwrite one `SKILL.md` document. The
/// name comes from the path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutSkillRequest {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    /// The markdown body of the `SKILL.md` file.
    pub body: String,
}

impl PutSkillRequest {
    /// The `skill.save` request for the path's `name`.
    pub fn into_save(self, name: String) -> SkillSaveRequest {
        SkillSaveRequest {
            name,
            description: self.description,
            context: self.context,
            body: self.body,
        }
    }
}

/// `GET /v1/skills` query parameters: the work context to list skills for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SkillListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// `DELETE /v1/skills/{name}` query parameters: the work context the skill is
/// bound to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SkillDeleteQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// The default of [`PutScheduleRequest::enabled`]: a saved schedule fires.
fn default_schedule_enabled() -> bool {
    true
}

/// `PUT /v1/schedules/{id}`: create or overwrite one schedule. The id comes
/// from the path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutScheduleRequest {
    pub title: String,
    /// When it fires: an ISO 8601 datetime for a one-shot schedule or a cron
    /// expression for a repeating one.
    pub run_at: String,
    /// The stimulus text delivered when the schedule fires.
    pub text: String,
    /// How long a missed firing stays deliverable.
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(default = "default_schedule_enabled")]
    pub enabled: bool,
    /// The companion the schedule fires for; absent for a host-wide one.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
}

impl PutScheduleRequest {
    /// The `schedule.save` request for the path's `id`.
    pub fn into_save(self, id: String) -> ScheduleSaveRequest {
        ScheduleSaveRequest {
            id: Some(id),
            title: self.title,
            run_at: self.run_at,
            text: self.text,
            ttl_seconds: self.ttl_seconds,
            enabled: self.enabled,
            companion_id: self.companion_id,
        }
    }
}

/// `GET /v1/schedules` query parameters: the companion to list schedules
/// for. Absent means every schedule.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ScheduleListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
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

    #[test]
    fn resource_bodies_fill_the_path_ids_into_the_action_requests() -> anyhow::Result<()> {
        let memory = PutMemoryRequest {
            text: Some("tea".to_owned()),
            importance: None,
            base_revision: Some(3),
        };
        assert_eq!(
            memory.into_update("m1".to_owned()),
            MemoryUpdateRequest {
                id: "m1".to_owned(),
                text: Some("tea".to_owned()),
                importance: None,
                base_revision: Some(3),
            }
        );

        let mind = PutMindRequest {
            emotion: Some("calm".to_owned()),
            relationship: None,
            tendency: None,
            interest: None,
            base_revision: 7,
        };
        assert_eq!(
            mind.into_update(CompanionId::from("ene")),
            MindUpdateRequest {
                companion_id: CompanionId::from("ene"),
                emotion: Some("calm".to_owned()),
                relationship: None,
                tendency: None,
                interest: None,
                base_revision: 7,
            }
        );

        let skill = PutSkillRequest {
            description: None,
            context: Some("ene".to_owned()),
            body: "# Build".to_owned(),
        };
        assert_eq!(
            skill.into_save("build".to_owned()),
            SkillSaveRequest {
                name: "build".to_owned(),
                description: None,
                context: Some("ene".to_owned()),
                body: "# Build".to_owned(),
            }
        );

        // A schedule defaults to enabled, and the path id becomes the
        // schedule's id.
        let schedule: PutScheduleRequest = serde_json::from_value(json!({
            "title": "water",
            "run_at": "0 9 * * *",
            "text": "Water the plants."
        }))?;
        assert!(schedule.enabled);
        assert_eq!(schedule.ttl_seconds, None);
        assert_eq!(
            schedule.into_save("s1".to_owned()),
            ScheduleSaveRequest {
                id: Some("s1".to_owned()),
                title: "water".to_owned(),
                run_at: "0 9 * * *".to_owned(),
                text: "Water the plants.".to_owned(),
                ttl_seconds: None,
                enabled: true,
                companion_id: None,
            }
        );
        Ok(())
    }

    #[test]
    fn erase_and_list_queries_default_and_keep_unknown_strings() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::from_value::<HistoryEraseRequest>(json!({}))?,
            HistoryEraseRequest::default()
        );
        assert_eq!(
            serde_json::from_value::<ErasePluginDataQuery>(json!({}))?,
            ErasePluginDataQuery::default()
        );
        assert_eq!(
            serde_json::from_value::<SkillListQuery>(json!({}))?,
            SkillListQuery::default()
        );
        assert_eq!(
            serde_json::from_value::<ScheduleListQuery>(json!({}))?,
            ScheduleListQuery::default()
        );

        // Only `delete` deletes the shared messages; unknown strings such as
        // `keep` still deserialize and keep them.
        let delete: DeleteCompanionQuery =
            serde_json::from_value(json!({ "shared_messages": "delete" }))?;
        assert!(delete.deletes_shared());
        let keep: DeleteCompanionQuery =
            serde_json::from_value(json!({ "shared_messages": "keep" }))?;
        assert!(!keep.deletes_shared());
        assert!(!DeleteCompanionQuery::default().deletes_shared());
        assert_eq!(
            serde_json::to_value(SharedMessagesAction::Delete)?,
            json!("delete")
        );

        // OpenAPI documents the known action even though the wire field stays
        // a plain string for backward compatibility: the parameter references
        // the SharedMessagesAction component schema.
        use utoipa::IntoParams;
        let params = DeleteCompanionQuery::into_params(|| None);
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "shared_messages");
        let documented = serde_json::to_value(&params[0])?.to_string();
        assert!(
            documented.contains("SharedMessagesAction"),
            "the parameter references the action schema: {documented}"
        );
        let action_schema =
            serde_json::to_value(<SharedMessagesAction as utoipa::PartialSchema>::schema())?
                .to_string();
        assert!(
            action_schema.contains("delete"),
            "the action schema lists delete: {action_schema}"
        );
        Ok(())
    }
}
