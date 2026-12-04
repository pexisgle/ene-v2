//! Provider authority and credential retention for connections.
use crate::{error::invalid, model::receiver, store};
use anyhow::Result;
use ene_rpc::{Connection, Plugin, ProviderKind};
use sqlx::SqliteConnection;

pub(crate) async fn authority(
    db: &mut SqliteConnection,
    connection: &Connection,
) -> Result<String> {
    if connection.kind != ProviderKind::Plugin {
        return Ok(String::new());
    }
    let plugin: Plugin = store::get(db, "plugin", &connection.plugin_id)
        .await?
        .ok_or_else(|| invalid("provider package is not installed"))?;
    // Non-provider entrypoints (e.g. ACP harnesses) have their own grants.
    Ok(plugin
        .provider_auth_identities
        .get(&connection.entrypoint)
        .cloned()
        .unwrap_or_default())
}

/// A provider change retires pending model lists, probes and jobs for these connections.
pub(crate) async fn invalidate_connections(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    plugin_id: &str,
) -> Result<()> {
    for mut connection in store::list::<Connection>(tx, "connection").await? {
        if connection.kind == ProviderKind::Plugin && connection.plugin_id == plugin_id {
            store::put_setting(tx, connection.revision, &mut connection).await?;
        }
    }
    Ok(())
}

pub(super) async fn retain_credential(
    db: &mut SqliteConnection,
    value: &mut Connection,
) -> Result<()> {
    let old = store::get::<Connection>(db, "connection", &value.id).await?;
    let changed_receiver = old.as_ref().is_some_and(|old| {
        receiver(old)
            .ok()
            .zip(receiver(value).ok())
            .is_none_or(|(before, after)| before != after)
    });
    value.credential_configured = old
        .as_ref()
        .is_some_and(|old| old.credential_configured && !changed_receiver);
    if changed_receiver
        && old
            .as_ref()
            .is_some_and(|old| old.credential_env == value.credential_env)
    {
        value.credential_env = None;
    }
    Ok(())
}
