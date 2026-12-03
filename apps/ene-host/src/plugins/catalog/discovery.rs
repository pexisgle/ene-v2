//! Resolve each host plugin ID from its bundled version and its installed user release.
use super::{Package, legacy};
use crate::{actor::Host, plugins::registration, store};
use anyhow::Result;
use ene_plugin_runtime::PluginRoots;
use ene_rpc as w;
use semver::Version;
use sqlx::SqlitePool;
use std::{cmp::Ordering, collections::BTreeMap, path::Path};

pub(crate) async fn ensure_bundled(host: &Host) -> Result<()> {
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let roots = crate::plugins::roots(&db)?;
    let scan = roots.clone();
    let packages = tokio::task::spawn_blocking(move || scan.discover()).await??;
    legacy::upgrade(host, &db, &roots, &packages).await?;
    if let Some(old) =
        crate::configuration::providers::rename_openai(host, &roots, &packages).await?
    {
        super::super::installation::retire_legacy(&roots, &old).await?;
    }
    reconcile(host, &db, &roots, packages).await
}

async fn reconcile(
    host: &Host,
    db: &SqlitePool,
    roots: &PluginRoots,
    packages: Vec<Package>,
) -> Result<()> {
    let mut candidates: BTreeMap<String, Vec<Package>> = BTreeMap::new();
    for package in packages {
        if package
            .manifest
            .entrypoints
            .iter()
            .any(|entry| entry.target != ene_plugin::Target::Client)
        {
            candidates
                .entry(package.manifest.id.clone())
                .or_default()
                .push(package);
        }
    }
    let mut registered = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    registered
        .extend(store::list::<w::Plugin>(&mut *db.acquire().await?, "unavailable_plugin").await?);
    for plugin in &registered {
        // An imported version remains a candidate even after a newer bundled version overtook it.
        let digest =
            store::get::<String>(&mut *db.acquire().await?, "user_plugin_release", &plugin.id)
                .await?;
        let choices = candidates.entry(plugin.id.clone()).or_default();
        if let Some(digest) = digest {
            let path = registration::managed_path(roots, &plugin.id, &digest);
            let scan = roots.clone();
            let package = tokio::task::spawn_blocking(move || scan.load(&path)).await?;
            if let Ok(package) = package
                && package.manifest.id == plugin.id
                && package.revision == digest
            {
                choices.push(package);
            }
        }
    }

    for (id, mut choices) in candidates {
        let old = registered.iter().find(|p| p.id == id);
        if old.is_none()
            && store::get::<bool>(&mut *db.acquire().await?, "removed_bundle", &id)
                .await?
                .unwrap_or(false)
        {
            continue;
        }
        let selected = select(host, roots, old, &mut choices).await?;
        if !selected && let Some(old) = old {
            suspend(host, old.id.clone(), old.revision).await?;
        }
    }
    Ok(())
}

async fn select(
    host: &Host,
    roots: &PluginRoots,
    old: Option<&w::Plugin>,
    choices: &mut Vec<Package>,
) -> Result<bool> {
    // A changed package reusing its active release number cannot silently take its place.
    choices.retain(|candidate| !reuses_version(old, candidate));
    choices.sort_by(|left, right| precedence(right, left, old, roots));
    for candidate in choices.drain(..) {
        let package_id = candidate.manifest.id.clone();
        let scan = roots.clone();
        let Ok(package) =
            tokio::task::spawn_blocking(move || registration::pin_user_release(&scan, candidate))
                .await?
        else {
            tracing::warn!(plugin_id = %package_id, "could not pin discovered plugin");
            continue;
        };
        let enabled = old.is_none_or(|old| old.enabled);
        let Ok(plugin) = registration::inspect(host, &package, old, enabled).await else {
            tracing::warn!(plugin_id = %package_id, "incompatible discovered plugin");
            continue;
        };
        registration::publish(
            host,
            plugin,
            old.map_or(0, |p| p.revision),
            package.root.starts_with(&roots.user),
            None,
        )
        .await?;
        if let Some(old) = old.filter(|p| Path::new(&p.path) != package.root) {
            super::super::installation::retire_legacy(roots, old).await?;
        }
        return Ok(true);
    }
    Ok(false)
}

fn reuses_version(old: Option<&w::Plugin>, candidate: &Package) -> bool {
    let Some(old) = old.filter(|p| p.package_digest != candidate.revision) else {
        return false;
    };
    let Ok(version) = Version::parse(&candidate.manifest.version) else {
        return true;
    };
    Version::parse(&old.version).is_ok_and(|previous| previous.cmp_precedence(&version).is_eq())
}

/// Hide an unavailable release from every execution path and the settings UI while retaining
/// its enabled state and last approved grant for when a compatible package returns.
async fn suspend(host: &Host, id: String, revision: i64) -> Result<()> {
    host.call(move |actor| Box::pin(async move {
        let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
        let moved = sqlx::query("UPDATE records SET kind='unavailable_plugin' WHERE kind='plugin' AND id=? AND revision=?")
            .bind(&id).bind(revision).execute(&mut *tx).await?;
        if moved.rows_affected() != 0 {
            crate::configuration::providers::invalidate_connections(&mut tx, &id).await?;
        }
        tx.commit().await?;
        Ok(())
    })).await
}

fn precedence(
    a: &Package,
    b: &Package,
    active: Option<&w::Plugin>,
    roots: &PluginRoots,
) -> Ordering {
    let version = |pkg: &Package| Version::parse(&pkg.manifest.version).ok();
    let order = match (version(a), version(b)) {
        (Some(a), Some(b)) => a.cmp_precedence(&b),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    };
    let approved = |p: &Package| active.is_some_and(|old| old.package_digest == p.revision);
    order
        .then_with(|| approved(a).cmp(&approved(b)))
        .then_with(|| {
            a.root
                .starts_with(&roots.bundled)
                .cmp(&b.root.starts_with(&roots.bundled))
        })
        .then_with(|| a.root.cmp(&b.root))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::Actor;
    use private_fs::PrivateDir;
    use serde_json::json;

    fn release(root: &Path, version: &str, adapter: &str) -> Result<()> {
        let manifest = json!({
            "id":"example","name":"Example","version":version,"contract_version":ene_plugin::CONTRACT_VERSION,
            "entrypoints":[{"id":"model","target":"host","provides":["llm"],
                "provider":{"id":"example","destinations":["https://example.test"],"auth":{"type":"none"},
                  "operations":{"llm":{"route":{"rig":adapter}}}}}]
        });
        PrivateDir::ensure(root)?
            .ensure_dir("example")?
            .write_atomic_durable("manifest.json", &serde_json::to_vec(&manifest)?)?;
        Ok(())
    }

    #[tokio::test]
    async fn upgrading_the_bundled_layout_distinguishes_shipped_bytes_from_user_releases()
    -> Result<()> {
        let state = tempfile::tempdir()?;
        let install = tempfile::tempdir()?;
        let roots = PluginRoots {
            bundled: install.path().join("plugins"),
            user: state.path().join("plugins"),
        };
        let (host, running) = Actor::start(state.path().into()).await?;
        let db = host
            .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
            .await?;
        let distribution = crate::plugins::roots(&db)?;
        let mut tx = db.begin().await?;
        sqlx::query("DELETE FROM records WHERE kind='plugin' OR (kind='migration' AND id='two-plugin-roots-v1')").execute(&mut *tx).await?;
        let _user_library = PrivateDir::ensure(&roots.user)?;
        let _distribution_library = PrivateDir::ensure(&roots.bundled)?;
        let mut old_folders = Vec::new();
        for id in ["anthropic", "gemini"] {
            let former = roots.user.join(uuid::Uuid::new_v4().to_string());
            let staged = PrivateDir::ensure(&former)?;
            let bundled = distribution.load(&distribution.bundled.join(id))?;
            let raw = bundled.code("manifest.json")?;
            let mut descriptor: serde_json::Value = serde_json::from_slice(raw)?;
            if id == "anthropic" {
                staged.write_atomic_durable("manifest.json", raw)?;
                staged.write_atomic_durable("operator-notes.txt", b"keep")?;
            } else {
                descriptor["version"] = json!("0.9.0");
                staged.write_atomic_durable("manifest.json", &serde_json::to_vec(&descriptor)?)?;
            }
            let former_package = roots.load(&former)?;
            let mut registered = super::super::metadata(&former_package, false)?;
            registered.path = former.to_str().unwrap().to_owned();
            store::put_setting(&mut tx, 0, &mut registered).await?;
            descriptor["version"] = json!("1.1.0");
            PrivateDir::ensure(roots.bundled.join(id))?
                .write_atomic_durable("manifest.json", &serde_json::to_vec(&descriptor)?)?;
            old_folders.push(former);
        }
        tx.commit().await?;
        let packages = roots.discover()?;
        legacy::upgrade(&host, &db, &roots, &packages).await?;
        reconcile(&host, &db, &roots, packages).await?;
        let mut read = db.acquire().await?;
        for id in ["anthropic", "gemini"] {
            let active: w::Plugin = store::get(&mut read, "plugin", id).await?.unwrap();
            assert_eq!(Path::new(&active.path), roots.bundled.join(id));
            assert_eq!(active.version, "1.1.0");
            assert!(!active.enabled);
        }
        assert!(
            store::get::<String>(&mut read, "user_plugin_release", "anthropic")
                .await?
                .is_none()
        );
        let custom = store::get::<String>(&mut read, "user_plugin_release", "gemini")
            .await?
            .unwrap();
        assert_eq!(
            roots
                .load(&roots.user.join("gemini").join(custom))?
                .manifest
                .version,
            "0.9.0"
        );
        assert_eq!(
            std::fs::read(old_folders[0].join("operator-notes.txt"))?,
            b"keep"
        );
        assert!(!old_folders[0].join("manifest.json").exists());
        assert!(!old_folders[1].exists());
        drop(read);
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn compatible_versions_survive_changes_in_both_roots_and_removal() -> Result<()> {
        let state = tempfile::tempdir()?;
        let install = tempfile::tempdir()?;
        let roots = PluginRoots {
            bundled: install.path().join("plugins"),
            user: state.path().join("plugins"),
        };
        let (host, running) = Actor::start(state.path().into()).await?;
        let db = host
            .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
            .await?;
        let scan = || async { reconcile(&host, &db, &roots, roots.discover()?).await };
        let get = || async {
            Ok::<_, anyhow::Error>(
                store::get::<w::Plugin>(&mut *db.acquire().await?, "plugin", "example")
                    .await?
                    .unwrap(),
            )
        };
        release(&roots.bundled, "1.1.0", "openai")?;
        release(&roots.user, "1.2.0", "openai")?;
        scan().await?;
        let mut user = get().await?;
        assert_eq!(user.version, "1.2.0");
        assert_eq!(
            Path::new(&user.path),
            roots.user.join("example").join(&user.package_digest)
        );
        user.enabled = false;
        let mut tx = db.begin().await?;
        store::put_setting(&mut tx, user.revision, &mut user).await?;
        tx.commit().await?;

        release(&roots.user, "4.0.0", "unknown-adapter")?;
        scan().await?;
        assert_eq!(get().await?, user);
        release(&roots.bundled, "1.3.0", "openai")?;
        scan().await?;
        let shipped = get().await?;
        assert_eq!(Path::new(&shipped.path), roots.bundled.join("example"));
        assert_eq!(shipped.version, "1.3.0");
        assert!(!shipped.enabled);

        release(&roots.bundled, "1.1.0", "openai")?;
        scan().await?;
        let selected = get().await?;
        assert_eq!(selected.path, user.path);
        assert!(!selected.enabled);
        // Removing the active files with no usable fallback hides the row, preserving its state by ID.
        std::fs::remove_dir_all(&roots.bundled)?;
        std::fs::remove_dir_all(&selected.path)?;
        scan().await?;
        assert!(
            store::get::<w::Plugin>(&mut *db.acquire().await?, "plugin", "example")
                .await?
                .is_none()
        );
        let suspended: w::Plugin =
            store::get(&mut *db.acquire().await?, "unavailable_plugin", "example")
                .await?
                .unwrap();
        assert!(!suspended.enabled);
        release(&roots.bundled, "1.3.0", "openai")?;
        scan().await?;
        let selected = get().await?;
        assert_eq!(selected.version, "1.3.0");
        assert!(!selected.enabled);
        super::super::tests::remove(&host, selected).await?;
        scan().await?;
        assert!(
            store::get::<w::Plugin>(&mut *db.acquire().await?, "plugin", "example")
                .await?
                .is_none()
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
