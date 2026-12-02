use crate::plugins::runtime::Package;
use anyhow::{Result, ensure};
use private_fs::PrivateDir;
use std::path::Path;

pub(super) fn install(state: &Path, package: &Package) -> Result<String> {
    let root = state.join("plugins");
    PrivateDir::ensure(&root)?;
    let directory = root.join(uuid::Uuid::new_v4().to_string());
    let path = directory
        .to_str()
        .ok_or_else(|| crate::error::invalid("invalid installation path"))?;
    // The package directory and every file in it are created through the
    // private capability, so the plugin's code is never readable by another
    // account, not even while it is being written.
    let copy = (|| {
        let installed = PrivateDir::ensure(&directory)?;
        for name in std::iter::once("manifest.json").chain(
            package
                .manifest
                .entrypoints
                .iter()
                .map(|entry| entry.file.as_str())
                .filter(|name| !name.is_empty()),
        ) {
            let file = Path::new(name);
            let body = package.code(name)?;
            match file.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => {
                    let leaf = file
                        .file_name()
                        .ok_or_else(|| crate::error::invalid("invalid plugin entry path"))?;
                    installed
                        .ensure_dir_all(parent)?
                        .write_atomic_durable(leaf, body)?;
                }
                _ => installed.write_atomic_durable(file, body)?,
            }
        }
        drop(installed);
        ensure!(
            Package::load(&directory)?.revision == package.revision,
            "installed plugin digest differs"
        );
        Ok(())
    })();
    if copy.is_err() {
        let _removed = std::fs::remove_dir_all(&directory);
    }
    copy?;
    Ok(path.to_owned())
}

pub(super) fn is_installed(state: &Path, path: &Path) -> bool {
    path.parent() == Some(state.join("plugins").as_path())
        && path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
}

pub(crate) fn retire(state: &Path, path: &str) {
    let path = Path::new(path);
    if is_installed(state, path)
        && let Err(error) = std::fs::remove_dir_all(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("retired plugin package could not be removed");
    }
}

#[cfg(test)]
#[tokio::test]
async fn racing_registrations_keep_only_the_published_package() -> Result<()> {
    use crate::actor::Actor;
    use ene_rpc as w;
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
    let installed: Vec<_> = std::fs::read_dir(state.path().join("plugins"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    assert_eq!(installed, [Path::new(&published.path)]);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
