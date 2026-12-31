//! The stored half of the model side: the connections and assignments as they
//! live in [`SettingsStore`] (`config.json`), the secrets in the secret store,
//! and the daily usage rows in the core store.
//!
//! [`SettingsStore`]: ene_store::SettingsStore

use super::resolve::{StoredConnection, StoredModelAssignment, is_local_connection};
use crate::error::{KernelError, KernelResult};
use ene_domain::id::{CompanionId, ConnectionId, validate_slug};
use ene_store::{
    CoreStore, SettingsStore,
    credentials::SecretStore,
    records::{RecordReplacement, VersionedRecord},
    settings::{ConnectionData, ModelAssignmentData},
    usage::UsageRow,
};

/// The companion a host-wide call is counted under when no companion asked.
pub fn host_companion() -> CompanionId {
    CompanionId::from("host")
}

/// Converts one persisted connection entry back into [`StoredConnection`].
pub(super) fn stored_connection_from(id: ConnectionId, data: ConnectionData) -> StoredConnection {
    let mut connection = StoredConnection {
        id,
        adapter: data.adapter,
        label: data.label,
        endpoint: data.endpoint,
        secret_slot: data.secret_slot,
        settings: data.settings,
        is_local: false,
    };
    connection.is_local = is_local_connection(&connection);
    connection
}

/// Converts one [`StoredConnection`] into the shape persisted in `config.json`.
fn connection_data_of(connection: &StoredConnection) -> ConnectionData {
    ConnectionData {
        adapter: connection.adapter.clone(),
        label: connection.label.clone(),
        endpoint: connection.endpoint.clone(),
        secret_slot: connection.secret_slot.clone(),
        settings: connection.settings.clone(),
    }
}

/// Converts one persisted assignment entry back into [`StoredModelAssignment`].
fn stored_assignment_from(key: &str, data: ModelAssignmentData) -> StoredModelAssignment {
    let (slot, companion_id) = data.resolve_scope(key);
    StoredModelAssignment {
        slot,
        companion_id,
        connection_id: data.connection_id,
        model_id: data.model_id,
        settings: data.settings,
    }
}

/// Converts one [`StoredModelAssignment`] into the shape persisted in `config.json`.
/// Standard host-wide slots omit redundant `slot` / `companion_id` fields since
/// the map key carries them canonically.
fn assignment_data_of(assignment: &StoredModelAssignment) -> ModelAssignmentData {
    let explicit_scope = assignment.companion_id.is_some() || assignment.slot.contains(':');
    ModelAssignmentData {
        slot: explicit_scope.then(|| assignment.slot.clone()),
        companion_id: assignment.companion_id.clone(),
        connection_id: assignment.connection_id.clone(),
        model_id: assignment.model_id.clone(),
        settings: assignment.settings.clone(),
    }
}

/// Every stored connection, in id order.
pub fn list_connections(settings: &SettingsStore) -> Vec<StoredConnection> {
    list_connections_versioned(settings)
        .into_iter()
        .map(|record| record.value)
        .collect()
}

/// Every stored connection with its optimistic-lock revision, in id order.
pub fn list_connections_versioned(
    settings: &SettingsStore,
) -> Vec<VersionedRecord<StoredConnection>> {
    settings
        .list_connections()
        .into_iter()
        .map(|record| {
            let id = ConnectionId::from(record.id.clone());
            VersionedRecord {
                id: record.id,
                revision: record.revision,
                value: stored_connection_from(id, record.value),
            }
        })
        .collect()
}

/// Writes one connection, keeping its secret in the secret store. `secret` is
/// `None` to leave the saved key alone, `Some("")` to remove it and anything else
/// to replace it: saving a name or an address must not cost them the key.
pub async fn put_connection(
    settings: &SettingsStore,
    secrets: &SecretStore,
    connection: &StoredConnection,
    secret: Option<&str>,
    expected_revision: u64,
) -> KernelResult<u64> {
    validate_slug(connection.id.as_str())
        .map_err(|error| KernelError::invalid("id", error.to_string()))?;
    if connection.adapter.trim().is_empty() {
        return Err(KernelError::invalid(
            "adapter",
            "a connection needs the provider adapter it speaks",
        ));
    }
    let saved_slot = settings
        .get_connection(&connection.id)
        .and_then(|record| record.value.secret_slot);
    let removed = secret == Some("");
    let mut connection = connection.clone();
    connection.secret_slot = if removed {
        None
    } else {
        connection.secret_slot.or_else(|| saved_slot.clone())
    };
    let revision = settings
        .put_connection(
            connection.id.clone(),
            expected_revision,
            connection_data_of(&connection),
        )
        .await?;
    if removed {
        if let Some(slot) = saved_slot.as_deref() {
            secrets.delete(slot).await?;
        }
    } else if let (Some(slot), Some(secret)) = (connection.secret_slot.as_deref(), secret) {
        secrets.set(slot, Some(secret)).await?;
    }
    Ok(revision)
}

/// Removes one connection and its secret.
pub async fn delete_connection(
    settings: &SettingsStore,
    secrets: &SecretStore,
    connection_id: &ConnectionId,
) -> KernelResult<()> {
    let stored = settings.get_connection(connection_id);
    if let Some(slot) = stored
        .as_ref()
        .and_then(|record| record.value.secret_slot.as_deref())
    {
        secrets.delete(slot).await?;
    }
    settings.delete_connection(connection_id.clone()).await?;
    Ok(())
}

/// Every stored model assignment, in key order.
pub fn list_model_assignments(settings: &SettingsStore) -> Vec<StoredModelAssignment> {
    list_model_assignments_versioned(settings)
        .into_iter()
        .map(|record| record.value)
        .collect()
}

/// Every stored model assignment with its optimistic-lock revision, in key order.
pub fn list_model_assignments_versioned(
    settings: &SettingsStore,
) -> Vec<VersionedRecord<StoredModelAssignment>> {
    settings
        .list_model_assignments()
        .into_iter()
        .map(|record| {
            let value = stored_assignment_from(&record.id, record.value);
            VersionedRecord {
                id: record.id,
                revision: record.revision,
                value,
            }
        })
        .collect()
}

/// Replaces the assignments with exactly `assignments`, each paired with the
/// revision it was edited from. The whole set moves atomically, so one stale
/// revision refuses the save and changes nothing. A stored per-companion
/// override is never named by this call, so it is kept.
pub async fn put_model_assignments(
    settings: &SettingsStore,
    assignments: &[(StoredModelAssignment, u64)],
) -> KernelResult<()> {
    let connections = list_connections(settings);
    for (assignment, _) in assignments {
        if assignment.slot.trim().is_empty() {
            return Err(KernelError::invalid("slot", "an assignment needs a slot"));
        }
        if assignment.model_id.trim().is_empty() {
            return Err(KernelError::invalid(
                "model_id",
                format!("the `{}` slot needs a model", assignment.slot),
            ));
        }
        if !connections
            .iter()
            .any(|connection| connection.id == assignment.connection_id)
        {
            return Err(KernelError::not_found(format!(
                "connection {}",
                assignment.connection_id
            )));
        }
    }
    let entries = assignments
        .iter()
        .map(|(assignment, revision)| RecordReplacement {
            id: assignment.key(),
            expected_revision: *revision,
            value: assignment_data_of(assignment),
        })
        .collect();
    settings
        .replace_model_assignments(entries, |key, stored| {
            // Only a host-wide row may be deleted unnamed; a per-companion
            // override stays untouched.
            stored.resolve_scope(key).1.is_none()
        })
        .await?;
    Ok(())
}

/// The daily usage rows in one day range.
pub async fn query_usage(
    store: &CoreStore,
    from_day: Option<&str>,
    to_day: Option<&str>,
) -> KernelResult<Vec<UsageRow>> {
    Ok(store.query_usage(from_day, to_day).await?)
}
