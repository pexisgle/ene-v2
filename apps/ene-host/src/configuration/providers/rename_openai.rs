//! Rename the shipped 1.0.0 registration without transferring a third-party release's grants.
use super::{
    Connection, Host, OPENAI_GRANT, Plugin, ProviderKind, Result, rebind_credential, receiver,
    store,
};
use crate::plugins::catalog::OLD_OPENAI_DIGEST;
use ene_plugin_runtime::{Package, PluginRoots};
use sqlx::{Sqlite, Transaction};

const OLD: &str = "ene-openai";
const NEW: &str = "openai";
const MIGRATION: &str = "openai-package-id-v1";
const OLD_GRANT: &str = "a9162991be945bf91c918cd5f7fcecf3702ec18d8620ceea204ec3bef52547dd";
// The same shipped manifest with the new names. Discovery still verifies the installed files.
const RENAMED_DIGEST: &str = "124d92c054c60921781ccd688e2c102cbf7431462b885abfc1399284aa523734";

pub(crate) async fn rename_openai(
    host: &Host,
    roots: &PluginRoots,
    packages: &[Package],
) -> Result<Option<Plugin>> {
    let bundled = roots.bundled.join(NEW);
    if !packages.iter().any(|p| p.root == bundled) {
        return Ok(None);
    }
    let independent_source = packages
        .iter()
        .any(|p| p.manifest.id == OLD && p.revision != OLD_OPENAI_DIGEST);
    host.call(move |actor| {
        Box::pin(async move {
            let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
            if store::get::<bool>(&mut tx, "migration", MIGRATION)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let old = migrate_registration(&mut tx, &bundled.to_string_lossy(), independent_source)
                .await?;
            store::put(&mut tx, "migration", MIGRATION, 0, &true).await?;
            tx.commit().await?;
            Ok(old)
        })
    })
    .await
}

async fn migrate_registration(
    tx: &mut Transaction<'_, Sqlite>,
    path: &str,
    independent_source: bool,
) -> Result<Option<Plugin>> {
    let old = match store::get::<Plugin>(tx, "plugin", OLD).await? {
        Some(plugin) => Some(plugin),
        None => store::get(tx, "unavailable_plugin", OLD).await?,
    };
    let pin = store::get::<String>(tx, "user_plugin_release", OLD).await?;
    let removed = store::get::<bool>(tx, "removed_bundle", OLD)
        .await?
        .unwrap_or(false);
    if !removed
        && (independent_source
            || old
                .as_ref()
                .is_none_or(|p| p.package_digest != OLD_OPENAI_DIGEST)
            || pin.is_some_and(|digest| digest != OLD_OPENAI_DIGEST))
    {
        return Ok(None);
    }
    // A separately registered destination keeps its own identity and credentials.
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM records WHERE id=? AND kind IN ('plugin','unavailable_plugin','removed_bundle'))",
    ).bind(NEW).fetch_one(&mut **tx).await? {
        return Ok(None);
    }
    if removed {
        store::put(tx, "removed_bundle", NEW, 0, &true).await?;
    } else if let Some(mut renamed) = old.clone() {
        renamed.id = NEW.into();
        renamed.path = path.into();
        renamed.package_digest = RENAMED_DIGEST.into();
        renamed
            .provider_auth_identities
            .insert("models".into(), OPENAI_GRANT.into());
        // Keep it unavailable until normal discovery selects and verifies the actual release.
        sqlx::query(
            "INSERT INTO records(kind,id,revision,body) VALUES('unavailable_plugin',?,?,?)",
        )
        .bind(NEW)
        .bind(renamed.revision)
        .bind(sqlx::types::Json(renamed))
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("DELETE FROM records WHERE id=? AND kind IN ('plugin','unavailable_plugin','user_plugin_release')")
        .bind(OLD).execute(&mut **tx).await?;
    // An old manually placed copy can still exist on disk after the update.
    sqlx::query(
        "INSERT OR IGNORE INTO records(kind,id,revision,body) VALUES('removed_bundle',?,1,'true')",
    )
    .bind(OLD)
    .execute(&mut **tx)
    .await?;
    migrate_connections(tx, removed).await?;
    Ok(old)
}

async fn migrate_connections(tx: &mut Transaction<'_, Sqlite>, removed: bool) -> Result<()> {
    for mut connection in store::list::<Connection>(tx, "connection").await? {
        if connection.kind != ProviderKind::Plugin || connection.plugin_id != OLD {
            continue;
        }
        let approved =
            connection.entrypoint == "models" && connection.provider_auth_identity == OLD_GRANT;
        // A deletion marker alone cannot identify which release owned a different grant.
        if removed && !approved {
            continue;
        }
        let previous = receiver(&connection)?;
        connection.plugin_id = NEW.into();
        if approved {
            connection.provider_auth_identity = OPENAI_GRANT.into();
            rebind_credential(tx, &mut connection, previous).await?;
        } else {
            connection.credential_configured = false;
            connection.credential_env = None;
            connection.provider_auth_identity.clear();
        }
        store::put_setting(tx, connection.revision, &mut connection).await?;
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn rename_transfers_only_credentials_bound_to_the_original_receiver() -> Result<()> {
    let state = tempfile::tempdir()?;
    let db = store::open(state.path()).await?;
    let mut tx = db.begin().await?;
    let mut package = Plugin {
        id: OLD.into(),
        package_digest: OLD_OPENAI_DIGEST.into(),
        ..Default::default()
    };
    store::put_setting(&mut tx, 0, &mut package).await?;
    for (id, grant) in [
        ("approved", OLD_GRANT),
        ("other", "different-grant"),
        ("stale-slot", OLD_GRANT),
    ] {
        let mut connection = Connection {
            id: id.into(),
            plugin_id: OLD.into(),
            entrypoint: "models".into(),
            kind: ProviderKind::Plugin.into(),
            endpoint: "https://api.openai.com/v1".into(),
            provider_auth_identity: grant.into(),
            credential_configured: true,
            ..Default::default()
        };
        store::put_setting(&mut tx, 0, &mut connection).await?;
        let destination = if id == "stale-slot" {
            "another-receiver".into()
        } else {
            receiver(&connection)?
        };
        sqlx::query("INSERT INTO credentials(connection_id,destination,slot) VALUES(?,?,?)")
            .bind(id)
            .bind(destination)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    migrate_registration(&mut tx, "/plugins/openai", false).await?;
    for c in store::list::<Connection>(&mut tx, "connection").await? {
        let destination: String =
            sqlx::query_scalar("SELECT destination FROM credentials WHERE connection_id=?")
                .bind(&c.id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(c.plugin_id, NEW);
        assert_eq!(c.credential_configured, c.id == "approved");
        assert_eq!(destination == receiver(&c)?, c.id == "approved");
    }
    Ok(())
}
