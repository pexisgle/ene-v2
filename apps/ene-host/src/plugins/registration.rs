//! Verify a package in one of the two plugin roots before publishing its registration.
use super::{catalog, runtime::Package};
use crate::{
    actor::Host,
    error::{conflict, invalid},
    store,
};
use anyhow::Result;
use ene_plugin_runtime::PluginRoots;
use ene_rpc as w;
use semver::Version;
use sqlx::SqliteConnection;
use std::path::PathBuf;

pub(crate) async fn put_plugin(host: Host, request: w::PluginChange) -> Result<w::Plugin> {
    let mutation = store::key(request.mutation.as_option())?.clone();
    let hash = store::fingerprint(&("put_plugin", &request))?;
    let supplied = request
        .plugin
        .into_option()
        .ok_or_else(|| invalid("plugin required"))?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    if let Some(saved) =
        store::replay(&mut *db.acquire().await?, &mutation.request_key, &hash).await?
    {
        return Ok(saved);
    }

    let roots = super::roots(&db)?;
    let source = PathBuf::from(&supplied.path);
    let package = tokio::task::spawn_blocking(move || {
        if source.starts_with(&roots.bundled) || source.starts_with(&roots.user) {
            let package = roots.load(&source)?;
            pin_user_release(&roots, package)
        } else {
            roots.import(&source)
        }
    })
    .await?
    .map_err(|error| {
        tracing::warn!(%error, "plugin package rejected");
        invalid("invalid or incompatible plugin package")
    })?;
    if !supplied.id.is_empty() && supplied.id != package.manifest.id {
        return Err(invalid("plugin package ID differs from its registration"));
    }
    let previous = known(&mut *db.acquire().await?, &package.manifest.id).await?;
    let expected = previous.as_ref().map_or(0, |old| old.revision);
    let folder_install = supplied.id.is_empty() && mutation.revision == 0;
    if mutation.revision != expected && !folder_install {
        return Err(conflict("plugin registration changed"));
    }

    let updating = previous
        .as_ref()
        .is_some_and(|old| old.path != supplied.path || folder_install);
    if let Some(old) = &previous
        && old.package_digest != package.revision
    {
        if !updating {
            return Err(conflict(
                "installed package changed; reload the package catalog",
            ));
        }
        if let Ok(old_version) = Version::parse(&old.version) {
            if !Version::parse(&package.manifest.version)
                .is_ok_and(|new| new.cmp_precedence(&old_version).is_gt())
            {
                return Err(conflict("replacement package version must be newer"));
            }
        } else if folder_install {
            return Err(conflict(
                "unversioned package replacement requires an explicit revision",
            ));
        }
    }
    let enabled = previous
        .as_ref()
        .filter(|_| updating)
        .map_or(supplied.enabled, |old| old.enabled);
    let plugin = inspect(&host, &package, previous.as_ref(), enabled, false).await?;
    let user = package.root.starts_with(super::roots(&db)?.user);
    publish(
        &host,
        plugin,
        expected,
        user,
        Some((mutation.request_key, hash)),
    )
    .await
}

/// Imported content is immutable. Discovery of a manually placed user folder also pins its accepted bytes.
pub(super) fn pin_user_release(roots: &PluginRoots, package: Package) -> Result<Package> {
    if package.root.parent() == Some(roots.user.as_path()) {
        return roots.import_package(&package);
    }
    Ok(package)
}

pub(super) async fn inspect(
    host: &Host,
    package: &Package,
    old: Option<&w::Plugin>,
    enabled: bool,
    shipped: bool,
) -> Result<w::Plugin> {
    if package
        .manifest
        .entrypoints
        .iter()
        .all(|e| e.target == ene_plugin::Target::Client)
    {
        return Err(invalid("package has no host entrypoints"));
    }
    catalog::validate(package)?;
    if package.manifest.entrypoints.iter().any(|entry| {
        entry
            .provider
            .as_ref()
            .is_some_and(|p| !p.operations.is_empty())
    }) && Version::parse(&package.manifest.version).is_err()
    {
        return Err(invalid(
            "provider package requires a semantic release version",
        ));
    }
    for entry in &package.manifest.entrypoints {
        if entry.target == ene_plugin::Target::Host && !entry.file.is_empty() {
            super::runtime::instance::Instance::load(
                package.clone(),
                entry.id.clone(),
                &host.shutdown,
            )
            .await
            .map_err(|error| {
                tracing::warn!(plugin_id = %package.manifest.id, %error, "host module rejected");
                invalid("invalid host module or ABI")
            })?;
        }
    }
    let mut plugin = catalog::metadata(package, enabled)?;
    plugin.path = package
        .root
        .to_str()
        .ok_or_else(|| invalid("invalid installation path"))?
        .to_owned();
    // A package shipped beside the host is as trusted as the host itself, so
    // only an imported package needs fresh consent for new reach.
    if !shipped
        && let Some(old) = old
        && old.package_digest != plugin.package_digest
        && (plugin
            .capabilities
            .iter()
            .any(|capability| !old.capabilities.contains(capability))
            || plugin
                .destinations
                .iter()
                .any(|destination| !old.destinations.contains(destination)))
    {
        plugin.enabled = false;
    }
    Ok(plugin)
}

pub(super) async fn publish(
    host: &Host,
    mut plugin: w::Plugin,
    expected: i64,
    user: bool,
    receipt: Option<(String, String)>,
) -> Result<w::Plugin> {
    host.call(move |actor| Box::pin(async move {
        let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some((key, hash)) = &receipt
            && let Some(saved) = store::replay(&mut tx, key, hash).await? {
            return Ok(saved);
        }
        let old: Option<w::Plugin> = store::get(&mut tx, "plugin", &plugin.id).await?;
        let previous_revision = if let Some(active) = &old { active.revision } else {
            store::get::<w::Plugin>(&mut tx, "unavailable_plugin", &plugin.id).await?.map_or(0, |p| p.revision)
        };
        if previous_revision != expected {
            return Err(conflict("plugin registration changed"));
        }
        if receipt.is_none() && old.is_none() && store::get::<bool>(&mut tx, "removed_bundle", &plugin.id).await?.unwrap_or(false) {
            return Err(conflict("plugin was removed during discovery"));
        }
        if user {
            sqlx::query("INSERT INTO records(kind,id,revision,body) VALUES('user_plugin_release',?,1,?) ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body WHERE body!=excluded.body")
                .bind(&plugin.id).bind(sqlx::types::Json(&plugin.package_digest)).execute(&mut *tx).await?;
        }
        plugin.revision = expected;
        if old.as_ref() != Some(&plugin) {
            store::put_setting(&mut tx, old.as_ref().map_or(0, |p| p.revision), &mut plugin).await?;
            sqlx::query("DELETE FROM records WHERE kind='unavailable_plugin' AND id=?")
                .bind(&plugin.id).execute(&mut *tx).await?;
            crate::configuration::providers::invalidate_connections(&mut tx, &plugin.id).await?;
        }
        if let Some((key, hash)) = receipt {
            sqlx::query("DELETE FROM records WHERE kind='removed_bundle' AND id=?").bind(&plugin.id).execute(&mut *tx).await?;
            store::acknowledge(&mut tx, &key, &hash, &plugin).await?;
        }
        tx.commit().await?;
        Ok(plugin)
    })).await
}

async fn known(db: &mut SqliteConnection, id: &str) -> Result<Option<w::Plugin>> {
    match store::get(db, "plugin", id).await? {
        Some(plugin) => Ok(Some(plugin)),
        None => store::get(db, "unavailable_plugin", id).await,
    }
}

pub(super) fn managed_path(roots: &PluginRoots, id: &str, digest: &str) -> PathBuf {
    roots.user.join(id).join(digest)
}
