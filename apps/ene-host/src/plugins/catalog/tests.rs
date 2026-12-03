use super::*;
use crate::{
    actor::{Actor, Host},
    plugins::put_plugin,
};
use private_fs::PrivateDir;
use serde_json::json;

fn mutation(revision: i64) -> w::Mutation {
    w::Mutation {
        request_key: uuid::Uuid::new_v4().to_string(),
        revision,
        ..Default::default()
    }
}

fn change(plugin: w::Plugin, revision: i64) -> w::PluginChange {
    w::PluginChange {
        mutation: Some(mutation(revision)).into(),
        plugin: Some(plugin).into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn bundled_operations_resolve_by_role_with_the_shipped_preset_counts() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    ensure_bundled(&host).await?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let preset = list(&db)
        .await?
        .presets
        .into_iter()
        .find(|p| p.plugin_id == "sakura" && p.roles.contains(&Role::Synthesis.into()))
        .unwrap();
    let connection = w::Connection {
        enabled: true,
        plugin_id: preset.plugin_id,
        entrypoint: preset.entrypoint,
        endpoint: preset.endpoint,
        ..Default::default()
    };
    let tts = resolve(&db, &connection, Some(Role::Synthesis)).await?;
    assert_eq!(tts.route, ProviderRoute::Wasm);
    assert_eq!(tts.endpoint, "https://api.ai.sakura.ad.jp/tts/v1");
    let chat = resolve(&db, &connection, None).await?;
    assert_eq!(chat.route, ProviderRoute::Rig("sakura".into()));
    assert_eq!(chat.endpoint, "https://api.ai.sakura.ad.jp/v1");
    assert_eq!(
        std::path::Path::new(&tts.plugin.path),
        crate::plugins::roots(&db)?.bundled.join("sakura")
    );
    assert_eq!(
        auth_identity(&tts.provider)?,
        tts.plugin.provider_auth_identities["models"]
    );

    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn bundled_provider_update_disable_and_removal_persist() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    ensure_bundled(&host).await?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let mut old: w::Plugin = store::get(&mut *db.acquire().await?, "plugin", "anthropic")
        .await?
        .unwrap();
    let original = old.provider_auth_identities.clone();
    old.enabled = false;
    old.provider_auth_identities.clear();
    old.version = "999.0.0".into();
    let revision = old.revision;
    let disabled = put_plugin(host.clone(), change(old, revision)).await?;
    assert_eq!(disabled.version, "1.0.0");
    assert_eq!(disabled.provider_auth_identities, original);
    assert!(
        !list(&db)
            .await?
            .presets
            .iter()
            .any(|p| p.plugin_id == "anthropic")
    );

    let source = tempfile::tempdir()?;
    let package_path = source.path().join("release");
    let dir = PrivateDir::ensure(&package_path)?;
    let mut descriptor: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../../plugins/bundled/anthropic/manifest.json"
    ))?;
    descriptor["version"] = json!("1.2.0");
    descriptor["name"] = json!("Updated Anthropic");
    let install = || {
        change(
            w::Plugin {
                path: package_path.to_string_lossy().into(),
                enabled: true,
                ..Default::default()
            },
            0,
        )
    };
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(&descriptor)?)?;
    let updated = put_plugin(host.clone(), install()).await?;
    assert_eq!(updated.version, "1.2.0");
    assert!(!updated.enabled);
    assert_eq!(
        std::path::Path::new(&updated.path),
        state
            .path()
            .join("plugins/anthropic")
            .join(&updated.package_digest)
    );
    assert_eq!(updated.provider_auth_identities, original);
    assert_eq!(put_plugin(host.clone(), install()).await?, updated);
    reject_invalid_releases(&host, &dir, &mut descriptor, install).await?;
    ensure_bundled(&host).await?;
    assert_eq!(
        store::get::<w::Plugin>(&mut *db.acquire().await?, "plugin", "anthropic")
            .await?
            .unwrap(),
        updated
    );

    descriptor["entrypoints"][0]["provider"]["operations"]["llm"]["route"] =
        json!({"rig": "anthropic"});
    descriptor["entrypoints"][0]["provider"]["auth"] =
        json!({"type":"header","name":"x-new-secret-header"});
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(&descriptor)?)?;
    let new_auth = put_plugin(host.clone(), install()).await?;
    assert_ne!(new_auth.provider_auth_identities, original);
    let revision = new_auth.revision;
    let enabled = enable(&host, new_auth, revision).await?;
    assert!(enabled.enabled);
    descriptor["version"] = json!("2.1.0");
    descriptor["entrypoints"][0]["provider"]["destinations"] =
        json!(["https://api.anthropic.com", "https://second.example"]);
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(&descriptor)?)?;
    let request = install();
    let expanded = put_plugin(host.clone(), request.clone()).await?;
    assert_eq!(put_plugin(host.clone(), request).await?, expanded);
    assert!(!expanded.enabled);
    assert!(
        enable(&host, expanded.clone(), enabled.revision)
            .await
            .is_err()
    );
    assert!(
        expanded
            .destinations
            .iter()
            .any(|d| d == "https://second.example")
    );
    remove(&host, expanded).await?;
    host.shutdown.cancel();
    running.await?;
    drop(db);
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    ensure_bundled(&host).await?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    assert!(
        !list(&db)
            .await?
            .presets
            .iter()
            .any(|p| p.plugin_id == "anthropic")
    );
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn a_changed_package_invalidates_only_its_connection_revisions() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let mut plugin: w::Plugin = store::get(&mut *db.acquire().await?, "plugin", "anthropic")
        .await?
        .unwrap();
    let mut bound = w::Connection {
        id: "company".into(),
        kind: w::ProviderKind::Plugin.into(),
        plugin_id: plugin.id.clone(),
        entrypoint: "models".into(),
        provider_auth_identity: plugin.provider_auth_identities["models"].clone(),
        ..Default::default()
    };
    let mut manual = w::Connection {
        id: "manual".into(),
        kind: w::ProviderKind::OpenaiCompatible.into(),
        ..Default::default()
    };
    let mut tx = db.begin().await?;
    store::put_setting(&mut tx, 0, &mut bound).await?;
    store::put_setting(&mut tx, 0, &mut manual).await?;
    tx.commit().await?;
    let change_request = |p: &w::Plugin| change(p.clone(), p.revision);
    put_plugin(host.clone(), change_request(&plugin)).await?;
    assert_eq!(
        store::get(&mut *db.acquire().await?, "connection", &bound.id).await?,
        Some(bound.clone())
    );

    plugin.enabled = false;
    let disabled = put_plugin(host.clone(), change_request(&plugin)).await?;
    let updated: w::Connection = store::get(&mut *db.acquire().await?, "connection", &bound.id)
        .await?
        .unwrap();
    assert!(updated.revision > bound.revision);
    bound.revision = updated.revision;
    assert_eq!(updated, bound);
    remove(&host, disabled).await?;
    let removed: w::Connection = store::get(&mut *db.acquire().await?, "connection", &bound.id)
        .await?
        .unwrap();
    assert!(removed.revision > updated.revision);
    assert_eq!(
        store::get(&mut *db.acquire().await?, "connection", &manual.id).await?,
        Some(manual)
    );
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

async fn enable(host: &Host, mut plugin: w::Plugin, revision: i64) -> Result<w::Plugin> {
    plugin.enabled = true;
    put_plugin(host.clone(), change(plugin, revision)).await
}

async fn reject_invalid_releases(
    host: &Host,
    dir: &PrivateDir,
    descriptor: &mut serde_json::Value,
    install: impl Fn() -> w::PluginChange,
) -> Result<()> {
    descriptor["version"] = json!("1.0.0");
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(descriptor)?)?;
    assert!(put_plugin(host.clone(), install()).await.is_err());
    descriptor["version"] = json!("1.2.0+local");
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(descriptor)?)?;
    assert!(put_plugin(host.clone(), install()).await.is_err());
    descriptor["version"] = json!("2.0.0");
    descriptor["entrypoints"][0]["provider"]["operations"]["llm"]["route"] =
        json!({"rig": "unknown-rig-adapter"});
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(descriptor)?)?;
    assert!(put_plugin(host.clone(), install()).await.is_err());
    descriptor["entrypoints"][0]["file"] = json!("provider.wasm");
    descriptor["entrypoints"][0]["provider"]["operations"]["llm"]["route"] = json!("wasm");
    dir.write_atomic_durable("provider.wasm", b"\0asm\x01\0\0\0")?;
    dir.write_atomic_durable("manifest.json", &serde_json::to_vec(descriptor)?)?;
    assert!(put_plugin(host.clone(), install()).await.is_err());
    descriptor["entrypoints"][0]
        .as_object_mut()
        .unwrap()
        .remove("file");
    Ok(())
}

pub(super) async fn remove(host: &Host, expanded: w::Plugin) -> Result<()> {
    host.call(move |actor| {
        Box::pin(async move {
            actor
                .delete_record(
                    "plugin",
                    w::DeleteRequest {
                        id: expanded.id,
                        mutation: Some(mutation(expanded.revision)).into(),
                        ..Default::default()
                    },
                )
                .await
        })
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn legacy_registration_recovers_only_verified_metadata_without_rebinding_a_secret()
-> Result<()> {
    let state = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let legacy_path = source.path().join("release");
    let mut legacy = copy_voicevox(&legacy_path)?;
    legacy.id = "local-voices".into();
    legacy.version = "original".into();
    legacy.entrypoints[0]
        .provider
        .as_mut()
        .unwrap()
        .operations
        .clear();
    PrivateDir::ensure(&legacy_path)?
        .write_atomic_durable("manifest.json", &serde_json::to_vec(&legacy)?)?;
    let package = Package::load(&legacy_path)?;
    // This older registration points outside both roots.
    let installed = legacy_path.to_str().unwrap().to_owned();
    let db = store::open(state.path()).await?;
    {
        let mut tx = db.begin().await?;
        let mut plugin = w::Plugin {
            id: legacy.id,
            path: installed,
            enabled: false,
            package_digest: package.revision.clone(),
            ..Default::default()
        };
        store::put_setting(&mut tx, 0, &mut plugin).await?;
        let mut connection = w::Connection {
            id: "old-connection".into(),
            kind: w::ProviderKind::Plugin.into(),
            plugin_id: plugin.id.clone(),
            entrypoint: "tts".into(),
            enabled: true,
            credential_env: Some("OLD_ENV_KEY".into()),
            ..Default::default()
        };
        store::put_setting(&mut tx, 0, &mut connection).await?;
        tx.commit().await?;
    }
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    let mut read = db.acquire().await?;
    let upgraded = store::get::<w::Plugin>(&mut read, "plugin", "local-voices")
        .await?
        .unwrap();
    assert_eq!(upgraded.version, "original");
    assert_eq!(upgraded.package_digest, package.revision);
    assert_eq!(
        std::path::Path::new(&upgraded.path),
        state
            .path()
            .join("plugins/local-voices")
            .join(&upgraded.package_digest)
    );
    assert!(!upgraded.enabled);
    assert_eq!(upgraded.provider_auth_identities.len(), 1);
    let conn = store::get::<w::Connection>(&mut read, "connection", "old-connection")
        .await?
        .unwrap();
    assert_eq!(conn.provider_auth_identity, "");
    assert_eq!(conn.credential_env.as_deref(), Some("OLD_ENV_KEY"));
    drop(read);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

fn copy_voicevox(destination: &std::path::Path) -> Result<Manifest> {
    let roots = crate::plugins::roots_for_data(destination)?;
    let package = roots.load(&roots.bundled.join("voicevox"))?;
    let directory = PrivateDir::ensure(destination)?;
    for name in ["manifest.json", "provider.wasm"] {
        directory.write_atomic_durable(name, package.code(name)?)?;
    }
    Ok(package.manifest)
}

#[test]
fn voicevox_package_cannot_choose_a_local_executable() -> Result<()> {
    let state = tempfile::tempdir()?;
    let root = state.path().join("package");
    let mut manifest = copy_voicevox(&root)?;
    let provider = manifest.entrypoints[0].provider.as_mut().unwrap();
    let preset = provider
        .operations
        .get_mut(&Extension::Tts)
        .unwrap()
        .preset
        .as_mut()
        .unwrap();
    preset.options = json!({"engine_path": "/example/engine"});
    PrivateDir::ensure(&root)?
        .write_atomic_durable("manifest.json", &serde_json::to_vec(&manifest)?)?;
    assert!(validate(&Package::load(&root)?).is_err());
    Ok(())
}

#[test]
fn credential_profiles_are_validated_at_registration_and_display_the_exchange_destination()
-> Result<()> {
    let state = tempfile::tempdir()?;
    let root = state.path().join("release");
    let dir = PrivateDir::ensure(&root)?;
    let mut descriptor: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../../plugins/bundled/anthropic/manifest.json"
    ))?;
    let exchange = json!({"type":"token_exchange", "token_endpoint":"https://issuer.example/token",
        "credential_field":"refresh_token", "parameters":{"grant_type":"refresh_token","provider.custom":"value"},
        "access_token_pointer":"/credentials/issued~1token"});
    let load = |descriptor: &serde_json::Value| -> Result<Package> {
        dir.write_atomic_durable("manifest.json", &serde_json::to_vec(descriptor)?)?;
        Package::load(&root)
    };
    descriptor["entrypoints"][0]["provider"]["auth"] = exchange.clone();
    let package = load(&descriptor)?;
    validate(&package)?;
    let registered = metadata(&package, true)?;
    let authority = registered.provider_auth_identities["models"].clone();
    assert!(
        registered
            .destinations
            .contains(&"https://issuer.example/token".into())
    );
    let provider = package.manifest.entrypoints[0].provider.as_ref().unwrap();
    assert_eq!(provider.destinations, ["https://api.anthropic.com"]);
    for (field, value) in [
        ("token_endpoint", json!("http://issuer.example/token")),
        (
            "token_endpoint",
            json!("https://issuer.example/token?credential=x"),
        ),
        ("credential_field", json!("grant_type")),
        ("credential_field", json!(" \t")),
        ("access_token_pointer", json!("access_token")),
        ("access_token_pointer", json!("/bad~2escape")),
        ("parameters", json!({"public": "x".repeat(4097)})),
    ] {
        let mut invalid = exchange.clone();
        invalid[field] = value;
        descriptor["entrypoints"][0]["provider"]["auth"] = invalid;
        assert!(validate(&load(&descriptor)?).is_err(), "{field}");
    }
    for auth in [
        json!({"type":"query","name":"key"}),
        json!({"type":"header","name":"invalid header"}),
        json!({"type":"header","name":"Host"}),
    ] {
        descriptor["entrypoints"][0]["provider"]["auth"] = auth;
        assert!(validate(&load(&descriptor)?).is_err());
    }
    descriptor["entrypoints"][0]["provider"]["auth"] =
        json!({"type":"header","name":"x-custom-key"});
    for headers in [
        json!({"X-CUSTOM-KEY":"overlap"}),
        json!({"X-Flag":"one","x-flag":"two"}),
        json!({"upgrade":"h2c"}),
        json!({"x-bad":"one\ntwo"}),
    ] {
        descriptor["entrypoints"][0]["provider"]["headers"] = headers;
        assert!(validate(&load(&descriptor)?).is_err());
    }
    descriptor["entrypoints"][0]["provider"]["headers"] = json!({"x-provider-version": "v2"});
    let package = load(&descriptor)?;
    validate(&package)?;
    assert_ne!(
        metadata(&package, true)?.provider_auth_identities["models"],
        authority
    );
    descriptor["entrypoints"][0]["provides"] = json!(["embedding"]);
    descriptor["entrypoints"][0]["provider"]["operations"] =
        json!({"embedding":{"route":{"rig":"anthropic"}}});
    assert!(validate(&load(&descriptor)?).is_err());
    Ok(())
}

#[tokio::test]
async fn speech_package_updates_preserve_the_selected_embedding_space() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (host, actor) = Actor::start(dir.path().into()).await?;
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await?;
    let connection = w::Connection {
        plugin_id: "sakura".into(),
        entrypoint: "models".into(),
        endpoint: "https://api.ai.sakura.ad.jp/v1".into(),
        enabled: true,
        ..Default::default()
    };
    let mut resolved = resolve(&db, &connection, Some(Role::Embedding)).await?;
    assert_eq!(resolved.embedding_width("vendor/Qwen3-Embedding-4B"), 2560);
    let original = resolved.embedding_identity(&connection)?;
    assert!(
        original.is_none(),
        "the bundled algorithm inherits its existing vector space"
    );
    resolved.package.revision = "release-with-updated-speech-guest".into();
    assert_eq!(resolved.embedding_identity(&connection)?, original);
    resolved.embedding_space = Some("sakura-embedding-v2".into());
    assert_ne!(resolved.embedding_identity(&connection)?, original);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}
