use anyhow::Result;
use std::path::Path;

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
