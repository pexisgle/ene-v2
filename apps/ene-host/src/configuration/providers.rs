//! Bind existing connections to their shipped provider only when the receiver is unchanged.
use crate::{actor::Host, error::invalid, model::receiver, plugins::catalog, store};
use anyhow::Result;
use ene_rpc::{Connection, Plugin, ProviderKind, ProviderPreset};
use sqlx::SqliteConnection;

mod rename_openai;
pub(crate) use rename_openai::rename_openai;
const OPENAI_GRANT: &str = "f4ae513d01c3e4b879205e7e398e63806abfc850dd7e1a1105eb654ea879dcc8";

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

// Immutable receiver identities audited against the pre-package native adapters.
// Changing a distributed manifest must never implicitly extend an existing key's grant.
fn legacy_grant(package: &str) -> Option<&'static str> {
    Some(match package {
        "anthropic" => "536b9f5a00dddacb789c25b771f0a7a5facc42893ca4e8d86d0c5c1fd99c2d86",
        "openai" => OPENAI_GRANT,
        "gemini" => "ccb4480edb19cd4c14d58832ce1fa15fa8e8806b96d2c03f12e23d2e173d4035",
        "google-agent-platform" => {
            "f8a5ed513dd5da2637f666dd08fc87f33b64589e03ce2f3db7570d4a5bc5e926"
        }
        "openrouter" => "4f2612e898fd1347e3bb6fd0e7c358dc7e0ec39b09d4f77edad8f53362e6a4d0",
        "sakura" => "d3bb30db6b4a0321b3106e2a0644158ea74b8c749680e72bbbc2df24aa7a18e1",
        _ => return None,
    })
}

fn previous_kind(preset: &ProviderPreset) -> ProviderKind {
    match preset.plugin_id.as_str() {
        "openrouter" | "anthropic" | "gemini" | "google-agent-platform" => ProviderKind::Native,
        "voicevox" => ProviderKind::Voicevox,
        _ => ProviderKind::OpenaiCompatible,
    }
}

fn matches(connection: &Connection, preset: &ProviderPreset) -> bool {
    !preset.plugin_id.is_empty()
        && connection.kind == previous_kind(preset)
        && connection.adapter == preset.adapter
        && connection.endpoint.trim_end_matches('/') == preset.endpoint.trim_end_matches('/')
        && (connection.kind != ProviderKind::OpenaiCompatible
            || !connection.adapter.is_empty()
            || connection.name == preset.label)
}

pub(crate) async fn migrate(host: &Host) -> Result<()> {
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let presets = catalog::migration_presets(&db).await?;
    host.call(move |actor| Box::pin(migrate_in(actor.db.clone(), presets)))
        .await
}

async fn migrate_in(db: sqlx::SqlitePool, presets: Vec<(ProviderPreset, String)>) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    const MIGRATION: &str = "bundled-providers-v1";
    if store::get::<bool>(&mut tx, "migration", MIGRATION)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let plugins: Vec<Plugin> = store::list(&mut tx, "plugin").await?;
    for mut connection in store::list::<Connection>(&mut tx, "connection").await? {
        let Some((preset, digest)) = presets.iter().find(|(p, _)| matches(&connection, p)) else {
            continue;
        };
        let Some(plugin) = plugins
            .iter()
            .find(|p| p.id == preset.plugin_id && p.package_digest == *digest)
        else {
            continue;
        };
        let Some(authority) = plugin.provider_auth_identities.get(&preset.entrypoint) else {
            continue;
        };
        if (connection.credential_configured || connection.credential_env.is_some())
            && legacy_grant(&plugin.id) != Some(authority.as_str())
        {
            continue;
        }
        let old_receiver = receiver(&connection)?;
        connection.kind = ProviderKind::Plugin.into();
        connection.plugin_id.clone_from(&preset.plugin_id);
        connection.entrypoint.clone_from(&preset.entrypoint);
        connection.provider_auth_identity.clone_from(authority);
        rebind_credential(&mut tx, &mut connection, old_receiver).await?;
        store::put_setting(&mut tx, connection.revision, &mut connection).await?;
    }
    store::put(&mut tx, "migration", MIGRATION, 0, &true).await?;
    tx.commit().await?;
    Ok(())
}

async fn rebind_credential(
    db: &mut SqliteConnection,
    connection: &mut Connection,
    old_receiver: String,
) -> Result<()> {
    if connection.credential_configured {
        let updated = sqlx::query(
            "UPDATE credentials SET destination=? WHERE connection_id=? AND destination=?",
        )
        .bind(receiver(connection)?)
        .bind(&connection.id)
        .bind(old_receiver)
        .execute(db)
        .await?;
        connection.credential_configured = updated.rows_affected() == 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::Actor;

    #[tokio::test]
    async fn startup_preserves_a_known_key_slot_and_a_manual_connection() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let mut original = Connection {
            id: "mine".into(),
            name: "Renamed Anthropic".into(),
            kind: ProviderKind::Native.into(),
            adapter: "anthropic".into(),
            endpoint: "https://api.anthropic.com".into(),
            enabled: true,
            credential_configured: true,
            ..Default::default()
        };
        let mut manual = Connection {
            id: "manual".into(),
            name: "My server".into(),
            kind: ProviderKind::OpenaiCompatible.into(),
            endpoint: "https://example.test/v1".into(),
            enabled: true,
            ..Default::default()
        };
        let mut tx = db.begin().await?;
        store::put_setting(&mut tx, 0, &mut original).await?;
        store::put_setting(&mut tx, 0, &mut manual).await?;
        sqlx::query("INSERT INTO credentials(connection_id,destination,slot) VALUES (?,?,?)")
            .bind(&original.id)
            .bind(receiver(&original)?)
            .bind("synthetic-slot")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let (host, actor) = Actor::start(state.path().into()).await?;
        let read = || async {
            store::get::<Connection>(&mut *db.acquire().await?, "connection", "mine")
                .await?
                .ok_or_else(|| invalid("lost connection"))
        };
        let migrated = read().await?;
        assert_eq!(migrated.kind, ProviderKind::Plugin);
        assert_eq!(migrated.plugin_id, "anthropic");
        assert_eq!(migrated.name, original.name);
        assert!(migrated.credential_configured && !migrated.provider_auth_identity.is_empty());
        let slot: (String, String) =
            sqlx::query_as("SELECT destination,slot FROM credentials WHERE connection_id='mine'")
                .fetch_one(&db)
                .await?;
        assert_eq!(slot, (receiver(&migrated)?, "synthetic-slot".into()));
        assert_eq!(
            store::get::<Connection>(&mut *db.acquire().await?, "connection", "manual").await?,
            Some(manual)
        );
        migrate(&host).await?;
        assert_eq!(read().await?, migrated);
        host.shutdown.cancel();
        actor.await?;
        Ok(())
    }
}
