//! Old UUID directories belong exclusively to the host. Immutable ID/digest releases
//! may also be active on a desktop and are retained when a registration is removed.
use anyhow::Result;
use ene_plugin_runtime::PluginRoots;
use std::path::Path;

fn is_legacy_install(state: &Path, path: &Path) -> bool {
    path.parent() == Some(state.join("plugins").as_path())
        && path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
}

/// Clean up an obsolete layout only when its contents still match the retired registration.
pub(super) async fn retire_legacy(roots: &PluginRoots, old: &ene_rpc::Plugin) -> Result<()> {
    let Some(data) = roots.user.parent() else {
        return Ok(());
    };
    if !is_legacy_install(data, Path::new(&old.path)) {
        return Ok(());
    }
    let roots = roots.clone();
    let old = old.clone();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&old.path);
        let Ok(package) = roots.load(path) else {
            return;
        };
        if package.manifest.id != old.id
            || package.revision != old.package_digest
            || path.file_name() == Some(std::ffi::OsStr::new(&old.id))
        {
            return;
        }
        let Ok(directory) = private_fs::PrivateDir::open(path) else {
            return;
        };
        let files = package
            .manifest
            .entrypoints
            .iter()
            .map(|e| e.file.as_str())
            .filter(|s| !s.is_empty())
            .chain(["manifest.json"])
            .collect::<std::collections::BTreeSet<_>>();
        let mut parents = std::collections::BTreeSet::new();
        for file in files {
            if directory
                .remove_file(file, private_fs::Durability::Full)
                .is_err()
            {
                return;
            }
            parents.extend(Path::new(file).ancestors().skip(1));
        }
        drop(directory);
        for parent in parents.into_iter().rev() {
            // remove_dir succeeds only for an empty directory.
            let _retired = std::fs::remove_dir(path.join(parent));
        }
    })
    .await?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn racing_registrations_keep_only_the_published_package() -> Result<()> {
    use crate::actor::Actor;
    use ene_rpc as w;
    use private_fs::PrivateDir;
    let state = tempfile::tempdir()?;
    let source = state.path().join("source");
    PrivateDir::ensure(&source)?.write_atomic_durable(
        "manifest.json",
        &serde_json::to_vec(&serde_json::json!({
            "contract_version":ene_plugin::CONTRACT_VERSION, "id":"sample", "name":"Sample",
            "version":"1", "entrypoints":[{"id":"agent","target":"acp","command":["acp"],
                "provides":["harness"]}]
        }))?,
    )?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    let request = |key: &str| w::PluginChange {
        mutation: Some(w::Mutation {
            request_key: key.into(),
            ..Default::default()
        })
        .into(),
        plugin: Some(w::Plugin {
            id: "sample".into(),
            path: source.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    let (left, right) = tokio::join!(
        super::put_plugin(host.clone(), request("first")),
        super::put_plugin(host.clone(), request("second")),
    );
    let (published, key) = match (left, right) {
        (Ok(plugin), Err(_)) => (plugin, "first"),
        (Err(_), Ok(plugin)) => (plugin, "second"),
        result => anyhow::bail!("expected one successful registration: {result:?}"),
    };
    assert_eq!(
        super::put_plugin(host.clone(), request(key)).await?,
        published
    );
    let parent = state.path().join("plugins/sample");
    let installed: Vec<_> = std::fs::read_dir(&parent)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    assert_eq!(installed, [Path::new(&published.path)]);
    assert_eq!(
        Path::new(&published.path),
        parent.join(&published.package_digest)
    );
    std::fs::remove_dir_all(source)?;
    let read = crate::plugins::roots_for_data(state.path())?.load(Path::new(&published.path))?;
    assert_eq!(read.revision, published.package_digest);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
