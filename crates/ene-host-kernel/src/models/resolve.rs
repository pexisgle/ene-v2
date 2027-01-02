//! The pure slot resolver: the stored connections and assignments, and every
//! rule about how a slot resolves to one model — the fallback chain, the
//! companion override, and the locality a `local_only` call may never leave.

use crate::error::{KernelError, KernelResult};
use ene_domain::{
    id::{BlobId, CompanionId, ConnectionId},
    types::Modality,
};
use ene_plugin_abi::{
    descriptor::ModelSlotDecl,
    host::{BlobReader, BoxFuture},
    model::{Message, UserContent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// The adapter id a local runtime declares.
pub const LOCAL_ADAPTER: &str = "local";
/// The host-wide Decision Model slot.
pub const SLOT_DECISION: &str = "decision";
/// The default slot of the language modality.
pub const SLOT_LANGUAGE: &str = "language";
/// The slot the core sliding summary uses.
pub const SLOT_SUMMARY: &str = "summary";

/// The host's blob store as the kernel needs it: reading a reference, and keeping
/// the blobs a companion's dialogue still names past their TTL. Plugins are
/// handed the read-only [`BlobReader`] side instead.
pub trait BlobKeeper: BlobReader {
    /// Replaces the blobs kept for one companion: the set is exactly
    /// `blob_ids`, so calling it twice with the same set changes nothing.
    fn keep_for<'a>(
        &'a self,
        companion_id: &'a CompanionId,
        blob_ids: BTreeSet<BlobId>,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// One provider connection as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredConnection {
    pub id: ConnectionId,
    /// The provider type the owning plugin declares.
    pub adapter: String,
    pub label: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// The secret-store account the API key lives under, never the key.
    #[serde(default)]
    pub secret_slot: Option<String>,
    #[serde(default)]
    pub settings: Map<String, Value>,
    /// A display hint; routing recomputes locality from the adapter and the
    /// endpoint so a stored flag can never send a `local_only` call to a cloud.
    #[serde(default)]
    pub is_local: bool,
}

/// One model assignment as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredModelAssignment {
    /// The slot this assignment fills, e.g. `language` or `approval.decision`.
    pub slot: String,
    /// The companion the assignment overrides for, when it is an override.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
    pub connection_id: ConnectionId,
    pub model_id: String,
    #[serde(default)]
    pub settings: Map<String, Value>,
}

impl StoredModelAssignment {
    /// The `records` id of this assignment.
    pub fn key(&self) -> String {
        match &self.companion_id {
            Some(companion) => format!("{companion}:{}", self.slot),
            None => self.slot.clone(),
        }
    }
}

/// Whether a connection stays on this machine: only the `local` adapter or a
/// loopback endpoint counts, so a cloud connection can never be mistaken for one.
pub fn is_local_connection(connection: &StoredConnection) -> bool {
    connection.adapter == LOCAL_ADAPTER
        || connection
            .endpoint
            .as_deref()
            .is_some_and(ene_domain::net::is_loopback_endpoint)
}

/// The slot a modality falls back to when nothing else is assigned.
pub fn modality_default_slot(modality: Modality) -> &'static str {
    match modality {
        Modality::Language => SLOT_LANGUAGE,
        Modality::Embedding => "embedding",
        Modality::Stt => "stt",
        Modality::Tts => "tts",
    }
}

/// What one model call asks for.
#[derive(Clone, Debug)]
pub struct SlotRequest<'a> {
    pub slot: &'a str,
    pub companion_id: Option<&'a CompanionId>,
    pub modality: Modality,
    pub local_only: bool,
    /// When true, skip assignments that explicitly declare `supports_images: false`.
    pub requires_images: bool,
}

/// What the resolver may choose from.
#[derive(Clone, Debug)]
pub struct ModelCatalog<'a> {
    pub connections: &'a [StoredConnection],
    pub assignments: &'a [StoredModelAssignment],
    /// The slots plugins declare, with their fallback chains.
    pub slots: &'a [ModelSlotDecl],
}

/// The model one slot resolved to.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedModel {
    /// The slot that actually answered, after following the chain.
    pub slot: String,
    pub connection: StoredConnection,
    pub model_id: String,
    /// The assignment's own settings.
    pub settings: Map<String, Value>,
    pub modality: Modality,
}

/// Resolves one slot: companion override, then host slot, down the declared
/// fallback chain, ending at the modality's default. A `local_only` request
/// skips every non-local connection and never falls back to a cloud model.
pub fn resolve_model_slot(
    catalog: &ModelCatalog<'_>,
    request: &SlotRequest<'_>,
) -> KernelResult<ResolvedModel> {
    resolve_model_candidates(catalog, request)?
        .into_iter()
        .next()
        .ok_or_else(|| unavailable_error(request))
}

/// Resolves every eligible model along the slot's fallback chain in priority
/// order, deduplicated by `(connection_id, model_id)`.
pub fn resolve_model_candidates(
    catalog: &ModelCatalog<'_>,
    request: &SlotRequest<'_>,
) -> KernelResult<Vec<ResolvedModel>> {
    let mut resolved = Vec::new();
    let mut seen: BTreeSet<(ConnectionId, String)> = BTreeSet::new();
    for slot in slot_chain(catalog.slots, request.slot, request.modality) {
        for candidate in candidates(catalog, &slot, request.companion_id) {
            let Some(connection) = catalog
                .connections
                .iter()
                .find(|connection| connection.id == candidate.connection_id)
            else {
                continue;
            };
            if request.local_only && !is_local_connection(connection) {
                continue;
            }
            if request.requires_images
                && candidate.settings.get("supports_images") == Some(&Value::Bool(false))
            {
                continue;
            }
            if seen.insert((connection.id.clone(), candidate.model_id.clone())) {
                resolved.push(ResolvedModel {
                    slot: slot.clone(),
                    connection: connection.clone(),
                    model_id: candidate.model_id.clone(),
                    settings: candidate.settings.clone(),
                    modality: request.modality,
                });
            }
        }
    }
    if resolved.is_empty() {
        return Err(unavailable_error(request));
    }
    Ok(resolved)
}

fn unavailable_error(request: &SlotRequest<'_>) -> KernelError {
    if request.local_only {
        KernelError::unavailable("no local model available")
    } else if request.requires_images {
        KernelError::unsupported_input(format!(
            "no image-capable model is assigned for the `{}` slot",
            request.slot
        ))
    } else {
        KernelError::unavailable(format!(
            "no model is assigned to the `{}` slot",
            request.slot
        ))
    }
}

/// Whether any user message carries an image part.
pub(super) fn messages_have_images(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::User { content } => content
            .iter()
            .any(|part| matches!(part, UserContent::Image(_))),
        _ => false,
    })
}

/// Whether one slot is assigned outright, without following its fallbacks.
pub fn is_slot_configured(
    catalog: &ModelCatalog<'_>,
    slot: &str,
    companion_id: Option<&CompanionId>,
) -> bool {
    candidates(catalog, slot, companion_id)
        .iter()
        .any(|candidate| {
            catalog
                .connections
                .iter()
                .any(|connection| connection.id == candidate.connection_id)
        })
}

/// The assignments a slot may use: the companion's override first, then the
/// host's own.
fn candidates<'a>(
    catalog: &'a ModelCatalog<'_>,
    slot: &str,
    companion_id: Option<&CompanionId>,
) -> Vec<&'a StoredModelAssignment> {
    let mut found = Vec::new();
    if let Some(companion) = companion_id {
        found.extend(
            catalog
                .assignments
                .iter()
                .filter(|assignment| assignment.slot == slot)
                .filter(|assignment| assignment.companion_id.as_ref() == Some(companion)),
        );
    }
    found.extend(
        catalog
            .assignments
            .iter()
            .filter(|assignment| assignment.slot == slot)
            .filter(|assignment| assignment.companion_id.is_none()),
    );
    found
}

/// The slots to try, in order, ending at the modality's default. A cycle in
/// the declared fallbacks stops the walk instead of hanging.
fn slot_chain(slots: &[ModelSlotDecl], slot: &str, modality: Modality) -> Vec<String> {
    let default = modality_default_slot(modality);
    let mut chain: Vec<String> = Vec::new();
    let mut current = Some(slot.to_owned());
    while let Some(id) = current {
        if chain.iter().any(|seen| seen == &id) {
            break;
        }
        let declared = slots
            .iter()
            .find(|declaration| declaration.id == id)
            .and_then(|declaration| declaration.fallback.clone());
        let next = declared.or_else(|| (id != default).then(|| default.to_owned()));
        chain.push(id);
        current = next;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(id: &str, adapter: &str, endpoint: Option<&str>) -> StoredConnection {
        StoredConnection {
            id: ConnectionId::from(id),
            adapter: adapter.to_owned(),
            label: id.to_owned(),
            endpoint: endpoint.map(str::to_owned),
            secret_slot: None,
            settings: Map::new(),
            is_local: false,
        }
    }

    fn assignment(slot: &str, connection_id: &str, model: &str) -> StoredModelAssignment {
        StoredModelAssignment {
            slot: slot.to_owned(),
            companion_id: None,
            connection_id: ConnectionId::from(connection_id),
            model_id: model.to_owned(),
            settings: Map::new(),
        }
    }

    fn resolve(
        connections: &[StoredConnection],
        assignments: &[StoredModelAssignment],
        slots: &[ModelSlotDecl],
        slot: &str,
        local_only: bool,
    ) -> KernelResult<ResolvedModel> {
        resolve_model_slot(
            &ModelCatalog {
                connections,
                assignments,
                slots,
            },
            &SlotRequest {
                slot,
                companion_id: None,
                modality: Modality::Language,
                local_only,
                requires_images: false,
            },
        )
    }

    #[test]
    fn a_declared_fallback_chain_is_followed_in_order() {
        let connections = vec![
            connection("cloud", "openai", Some("https://api.example.com")),
            connection("decision", "openai", Some("https://api.example.com")),
            connection("local", "local", Some("http://127.0.0.1:8080")),
        ];
        let assignments = vec![
            assignment("language", "local", "small"),
            assignment("decision", "decision", "fast"),
        ];
        let slots = vec![ModelSlotDecl {
            id: "approval.decision".to_owned(),
            modality: Modality::Language,
            fallback: Some(SLOT_DECISION.to_owned()),
            companion_overridable: false,
        }];
        let resolved = resolve(
            &connections,
            &assignments,
            &slots,
            "approval.decision",
            false,
        )
        .expect("the chain reaches decision");
        assert_eq!(resolved.slot, SLOT_DECISION);
        assert_eq!(resolved.model_id, "fast");

        let resolved = resolve(&connections, &assignments, &slots, "language", false)
            .expect("language is assigned");
        assert_eq!(resolved.slot, SLOT_LANGUAGE);
        assert_eq!(resolved.model_id, "small");
    }

    #[test]
    fn a_companion_override_wins_over_the_host_slot() {
        let connections = vec![
            connection("host", "openai", Some("https://api.example.com")),
            connection("special", "local", None),
        ];
        let mut overridden = assignment("language", "special", "companion-model");
        overridden.companion_id = Some(CompanionId::from("ene"));
        let assignments = vec![assignment("language", "host", "host-model"), overridden];
        let resolved = resolve_model_slot(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &[],
            },
            &SlotRequest {
                slot: "language",
                companion_id: Some(&CompanionId::from("ene")),
                modality: Modality::Language,
                local_only: false,
                requires_images: false,
            },
        )
        .expect("the override answers first");
        assert_eq!(resolved.model_id, "companion-model");

        let unresolved = resolve_model_slot(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &[],
            },
            &SlotRequest {
                slot: "language",
                companion_id: Some(&CompanionId::from("other")),
                modality: Modality::Language,
                local_only: false,
                requires_images: false,
            },
        )
        .expect("another companion takes the host slot");
        assert_eq!(unresolved.model_id, "host-model");
    }

    #[test]
    fn local_only_never_reaches_a_cloud_connection() {
        let connections = vec![
            connection("cloud", "openai", Some("https://api.example.com")),
            connection("lan", "openai-compatible", Some("http://192.168.1.9:8080")),
            connection(
                "loopback",
                "openai-compatible",
                Some("http://127.0.0.1:11434"),
            ),
        ];
        let assignments = vec![
            assignment("language", "cloud", "gpt"),
            assignment(SLOT_DECISION, "lan", "self-hosted"),
        ];
        let error = resolve(&connections, &assignments, &[], SLOT_DECISION, true)
            .expect_err("a LAN host is not this machine");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Unavailable);
        assert!(error.message.contains("no local model available"));

        let assignments = vec![
            assignment("language", "cloud", "gpt"),
            assignment(SLOT_DECISION, "loopback", "self-hosted"),
        ];
        let resolved = resolve(&connections, &assignments, &[], SLOT_DECISION, true)
            .expect("loopback is local");
        assert_eq!(resolved.connection.id, ConnectionId::from("loopback"));
    }

    #[test]
    fn a_cycle_in_the_declared_fallbacks_stops_the_walk() {
        let slots = vec![
            ModelSlotDecl {
                id: "a".to_owned(),
                modality: Modality::Language,
                fallback: Some("b".to_owned()),
                companion_overridable: false,
            },
            ModelSlotDecl {
                id: "b".to_owned(),
                modality: Modality::Language,
                fallback: Some("a".to_owned()),
                companion_overridable: false,
            },
        ];
        let error = resolve(&[], &[], &slots, "a", false).expect_err("nothing is assigned");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Unavailable);
        assert_eq!(slot_chain(&slots, "a", Modality::Language), vec!["a", "b"]);
    }

    #[test]
    fn locality_is_read_from_the_adapter_and_the_endpoint() {
        assert!(is_local_connection(&connection("a", "local", None)));
        assert!(is_local_connection(&connection(
            "b",
            "openai-compatible",
            Some("http://localhost:8080/v1")
        )));
        assert!(!is_local_connection(&connection(
            "c",
            "openai-compatible",
            // No scheme: not a URL, so it never counts as this machine.
            Some("127.0.0.1:11434")
        )));
        assert!(is_local_connection(&connection(
            "d",
            "openai-compatible",
            Some("http://[::1]:9000")
        )));
        assert!(!is_local_connection(&connection(
            "e",
            "openai",
            Some("https://api.example.com")
        )));
        assert!(!is_local_connection(&connection("f", "openai", None)));
        assert!(!is_local_connection(&connection(
            "g",
            "openai-compatible",
            Some("http://localhost.evil.example")
        )));
        assert!(!is_local_connection(&connection(
            "h",
            "openai-compatible",
            Some("http://127.0.0.1.evil.example")
        )));
    }

    #[test]
    fn a_loopback_endpoint_smuggling_userinfo_is_not_local() {
        for endpoint in [
            "http://127.0.0.1:11434@evil.com/v1",
            "http://localhost@evil.com/v1",
            "http://0.0.0.0:11434/v1",
        ] {
            assert!(
                !is_local_connection(&connection("x", "openai-compatible", Some(endpoint))),
                "`{endpoint}` is not this machine"
            );
        }
        for endpoint in [
            "http://127.0.0.1:11434/v1",
            "http://LOCALHOST:11434/v1",
            "http://[::1]:11434/v1",
        ] {
            assert!(
                is_local_connection(&connection("x", "openai-compatible", Some(endpoint))),
                "`{endpoint}` is this machine"
            );
        }
    }

    #[test]
    fn an_assignment_key_scopes_a_companion_override() {
        let mut overridden = assignment("language", "c", "m");
        assert_eq!(overridden.key(), "language");
        overridden.companion_id = Some(CompanionId::from("ene"));
        assert_eq!(overridden.key(), "ene:language");
    }

    #[test]
    fn a_configured_slot_is_told_apart_from_a_fallback() {
        let connections = vec![connection("local", "local", None)];
        let assignments = vec![assignment("language", "local", "small")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &assignments,
            slots: &[],
        };
        assert!(!is_slot_configured(&catalog, SLOT_SUMMARY, None));
        assert!(is_slot_configured(&catalog, "language", None));

        let orphan = vec![assignment(SLOT_SUMMARY, "gone", "small")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &orphan,
            slots: &[],
        };
        assert!(
            !is_slot_configured(&catalog, SLOT_SUMMARY, None),
            "an assignment to a deleted connection is not configured"
        );
    }

    #[test]
    fn image_requests_skip_models_marked_non_vision() {
        let connections = vec![
            connection("fast", "openai", Some("https://api.example.com")),
            connection("main", "openai", Some("https://api.example.com")),
        ];
        let mut text_only = assignment(SLOT_DECISION, "fast", "text-small");
        text_only
            .settings
            .insert("supports_images".to_owned(), Value::Bool(false));
        let assignments = vec![text_only, assignment(SLOT_LANGUAGE, "main", "vision-main")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &assignments,
            slots: &[],
        };
        let resolved = resolve_model_slot(
            &catalog,
            &SlotRequest {
                slot: SLOT_DECISION,
                companion_id: None,
                modality: Modality::Language,
                local_only: false,
                requires_images: true,
            },
        )
        .expect("falls back to vision-capable language model");
        assert_eq!(resolved.model_id, "vision-main");
        assert_eq!(resolved.slot, SLOT_LANGUAGE);
    }
}
