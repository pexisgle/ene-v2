use super::*;
use crate::{
    actor::{Actor, Host},
    testing::{TestActor, TestHost, child, holds},
};
use serde_json::json;

/// A plugin whose one server declares a fixed choice and a required secret.
const MANIFEST: &str = r#"{"id":"acme","name":"Acme","user_config":{
    "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
    "api_key":{"title":"API キー","sensitive":true,"required":true}},
    "mcp_servers":{"files":{"command":["true"],"env":{"KEY":"${user_config.api_key}"}}}}"#;

/// An installed folder of a plugin the host ships with.
const SHADOW: &str = r#"{"id":"web-search","name":"Web search (installed)"}"#;

/// Writes `plugins/<name>/plugin.json` in `state`, as unpacking does.
fn folder(state: &Path, name: &str, manifest: &str) -> Result<PathBuf> {
    let dir = state.join("plugins").join(name);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("plugin.json"), manifest)?;
    Ok(dir)
}

/// The test plugin as listed, refused when it is not.
async fn acme(actor: &Actor) -> Result<Installed> {
    let found = actor.host.plugins.find("acme").await?;
    found.context("acme is not listed")
}

/// Saves `settings` for the test plugin, leaving its switch alone.
async fn save(host: &Host, settings: &[(&str, &str)]) -> Result<w::Plugin> {
    let stated = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
    let change = w::PluginChange {
        id: "acme".into(),
        settings: settings.iter().map(stated).collect(),
        ..Default::default()
    };
    put_plugin(host, change).await
}

/// Switches the test plugin on or off.
async fn turn(host: &Host, enabled: bool) -> Result<w::Plugin> {
    let change = w::PluginChange {
        id: "acme".into(),
        enabled: Some(enabled),
        ..Default::default()
    };
    put_plugin(host, change).await
}

/// Allows the test plugin's server the way an answered card does.
async fn allow(host: &Host) -> Result<()> {
    let rule = w::Rule {
        receiver: "plugin/acme.files".into(),
        operation: "run".into(),
        effect: w::RuleEffect::Allow.into(),
        ..Default::default()
    };
    host.call(async move |actor| actor.put_rule(rule).await.map(drop))
        .await
}

/// How many rules the host still has.
async fn rules(host: &Host) -> Result<usize> {
    let settings = host.call(async |actor| actor.settings().await).await?;
    Ok(settings.rules.len())
}

/// A setting of a plugin as the client reads it.
fn setting(plugin: &w::Plugin, key: &str) -> w::PluginSetting {
    let found = plugin
        .settings
        .iter()
        .find(|setting| setting.field.key == key);
    found.cloned().unwrap_or_default()
}

/// The zip of a plugin folder that holds `files`, packed as the client does.
fn packed(files: &[(&str, &str)]) -> Result<Vec<u8>> {
    use std::io::Write as _;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in files {
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(*name, options)?;
        zip.write_all(text.as_bytes())?;
    }
    Ok(zip.finish()?.into_inner())
}

/// The server of the test plugin as a run is offered it, with the environment
/// it would start with.
async fn files(host: &Host) -> Result<Option<(crate::mcp::Server, Vec<(String, String)>)>> {
    let servers = host
        .call(async |actor| crate::mcp::servers(actor).await)
        .await?;
    let mut servers = servers.into_iter();
    let Some(server) = servers.find(|server| server.receiver == "plugin/acme.files") else {
        return Ok(None);
    };
    let crate::mcp::Origin::Plugin { command, secrets } = &server.origin else {
        anyhow::bail!("a plugin's server belongs to the plugin");
    };
    let env = environment(&host.credentials, command, secrets).await?;
    Ok(Some((server, env)))
}

/// A folder found on disk is listed under the id it is named after, off; one
/// that vanishes is no longer listed, and one that comes back with other
/// contents starts off again.
#[tokio::test]
async fn found_folders_start_disabled_and_vanished_ones_are_dropped() -> Result<()> {
    let actor = TestActor::new().await?;
    let state = actor.state.clone();
    let dir = folder(&state, "acme", MANIFEST)?;
    folder(&state, "renamed", r#"{"id":"other","name":"Other"}"#)?;
    let listed = actor.host.plugins.installed().await?;
    let ids: Vec<&str> = listed.iter().map(Installed::id).collect();
    assert!(ids.contains(&"acme") && !ids.contains(&"other"));
    let at = ids.iter().position(|id| *id == "acme").context("acme")?;
    assert!(!listed[at].kept.enabled && !listed[at].bundled);
    assert_eq!(listed[at].wire().parts, [w::plugin::Part::Mcp]);

    actor.host.plugins.keep_enabled("acme").await?;
    assert!(acme(&actor).await?.enabled());
    std::fs::remove_dir_all(&dir)?;
    assert!(acme(&actor).await.is_err());
    // A start drops what the vanished folder decided, so a folder that comes
    // back with other contents starts disabled.
    actor.host.plugins.forget_vanished().await?;
    folder(&state, "acme", r#"{"id":"acme","name":"Acme again"}"#)?;
    assert!(!acme(&actor).await?.kept.enabled);
    Ok(())
}

/// A bundled plugin waits disabled, wins over an installed copy of its id,
/// and cannot be replaced or deleted.
#[tokio::test]
async fn a_bundled_plugin_wins_and_is_never_replaced_or_deleted() -> Result<()> {
    let host = TestHost::new().await?;
    folder(host.state(), "web-search", SHADOW)?;
    let listed = host
        .call(async |actor| actor.host.plugins.installed().await)
        .await?;
    let at = listed.iter().position(|found| found.id() == "web-search");
    let search = &listed[at.context("web-search")?];
    assert!(search.bundled && !search.kept.enabled);
    assert_ne!(search.manifest.name, "Web search (installed)");

    let overwrite = packed(&[("plugin.json", SHADOW)])?;
    assert!(install(&host, overwrite).await.is_err());
    assert!(delete_plugin(&host, "web-search".into()).await.is_err());
    Ok(())
}

/// An archive that leaves its folder is refused; an installed or replaced plugin
/// waits disabled, and what was allowed for its tools goes with the old contents.
#[tokio::test]
async fn installing_a_plugin_waits_disabled_and_loses_what_was_allowed() -> Result<()> {
    let host = TestHost::new().await?;
    let escaping = packed(&[("plugin.json", MANIFEST), ("../escaped", "x")])?;
    assert!(install(&host, escaping).await.is_err());
    assert!(!host.state().join("escaped").exists());
    let plugins = host.state().join("plugins");
    assert_eq!(std::fs::read_dir(plugins)?.count(), 0);

    let fresh = packed(&[("plugin.json", MANIFEST)])?;
    assert!(!install(&host, fresh).await?.enabled);
    assert!(turn(&host, true).await?.enabled);
    allow(&host).await?;
    let replaced = packed(&[("plugin.json", MANIFEST), ("bin/tool", "new")])?;
    assert!(!install(&host, replaced).await?.enabled);
    let tool = host.state().join("plugins/acme/bin/tool");
    assert_eq!(std::fs::read_to_string(tool)?, "new");
    assert_eq!(rules(&host).await?, 0, "the allow went with the contents");

    // A folder removed by hand leaves no switch for the next install.
    assert!(turn(&host, true).await?.enabled);
    std::fs::remove_dir_all(host.state().join("plugins/acme"))?;
    let again = packed(&[("plugin.json", MANIFEST)])?;
    assert!(!install(&host, again).await?.enabled);
    Ok(())
}

/// What a plugin runs ends before its folder goes, whoever still uses it: Windows
/// keeps the folder a process runs in.
#[tokio::test]
async fn a_plugin_that_runs_can_be_replaced_and_deleted() -> Result<()> {
    let host = TestHost::new().await?;
    let mut speaker = child::command("ene_host::plugins::provider::tests::server");
    speaker.extend(["${port}".to_owned(), "gpu".to_owned()]);
    let progress = host.state().join("progress");
    let mut slow = child::command("ene_host::plugins::hooks::tests::slow");
    slow.push(progress.to_string_lossy().into_owned());
    let manifest = json!({
        "id": "acme", "name": "Acme",
        "mcp_servers": {
            "files": {"command": child::command("ene_host::scenarios::connections::echo")},
        },
        "providers": [{
            "id": "tts", "name": "TTS", "kinds": ["synthesis"], "api": "openai",
            "endpoint": "http://127.0.0.1:${port}/v1",
            "server": {"command": speaker, "env": {"KEY": "none"}},
        }],
        "hooks": {"activated": [slow]},
    });
    let archive = packed(&[("plugin.json", &manifest.to_string())])?;
    let provider = w::PluginProvider {
        plugin_id: "acme".into(),
        provider: "tts".into(),
        ..Default::default()
    };
    let listens = |port| std::net::TcpListener::bind(("127.0.0.1", port)).is_err();
    install(&host, archive.clone()).await?;
    for delete in [false, true] {
        turn(&host, true).await?;
        let (server, _) = files(&host).await?.context("files")?;
        let session = crate::mcp::session(&host, &server).await?;
        let address = host.plugins.reach(&host.credentials, &provider).await?;
        let port = address.parse::<reqwest::Url>()?.port().context("a port")?;
        assert!(session.running() && listens(port));
        let plugins = host.plugins.clone();
        let hook = tokio::spawn(async move { plugins.remark("ene", None).await });
        let far = |word: &str| std::fs::read_to_string(&progress).is_ok_and(|at| at == word);
        holds(async || Ok(far("runs"))).await?;
        if delete {
            delete_plugin(&host, "acme".into()).await?;
        } else {
            install(&host, archive.clone()).await?;
        }
        assert!(!session.running() && !listens(port) && far("ended"));
        // A run that read the old server before the change starts it no more.
        assert!(crate::mcp::session(&host, &server).await.is_err());
        hook.await?;
        assert_eq!(host.state().join("plugins/acme").exists(), !delete);
    }
    Ok(())
}

/// Saving a setting of either kind withdraws what was allowed for the plugin's
/// tools and gives its servers a new digest. A secret reaches only the server
/// that starts, and a value outside the choices or an undeclared key is refused
/// before anything is written.
#[tokio::test]
async fn a_saved_setting_reaches_the_server_and_a_secret_nobody_else() -> Result<()> {
    let host = TestHost::new().await?;
    folder(host.state(), "acme", MANIFEST)?;
    // A required secret that is not saved keeps the servers from starting.
    let on = turn(&host, true).await?;
    assert!(setting(&on, "api_key").missing);
    assert!(files(&host).await?.is_none());

    allow(&host).await?;
    let saved = save(&host, &[("api_key", "secret-value")]).await?;
    let key = setting(&saved, "api_key");
    assert!(!key.missing);
    assert!(key.field.r#type == w::setting_field::Type::Secret);
    assert!(key.configured && key.value.is_empty());
    assert_eq!(rules(&host).await?, 0, "the allow went");
    let (before, env) = files(&host).await?.context("files")?;
    assert_eq!(env, [("KEY".to_owned(), "secret-value".to_owned())]);

    // A plain setting is saved too, and changes what the server launches with.
    let plain = save(&host, &[("provider", "b")]).await?;
    assert_eq!(setting(&plain, "provider").value, "b");
    let (after, _) = files(&host).await?.context("files")?;
    assert_ne!(after.digest, before.digest);

    for refused in [("provider", "c"), ("unknown", "x")] {
        let both = [("api_key", "other-secret"), refused];
        assert!(save(&host, &both).await.is_err(), "{refused:?}");
    }
    let (kept, env) = files(&host).await?.context("files")?;
    assert_eq!(kept.digest, after.digest);
    assert_eq!(env[0].1, "secret-value");

    // An empty value forgets the secret again.
    let cleared = save(&host, &[("api_key", "")]).await?;
    assert!(!setting(&cleared, "api_key").configured);
    Ok(())
}

/// Deleting takes the folder, the record, the rules and the secrets with it.
#[tokio::test]
async fn deleting_removes_the_folder_the_record_the_rules_and_the_secrets() -> Result<()> {
    let host = TestHost::new().await?;
    let dir = folder(host.state(), "acme", MANIFEST)?;
    save(&host, &[("api_key", "secret-value")]).await?;
    allow(&host).await?;
    let plugin = host.call(async |actor| acme(actor).await).await?;
    let credentials = &host.credentials;
    let slot = &plugin.kept.secrets["api_key"];
    assert_eq!(credentials.read(slot).await?, "secret-value");

    delete_plugin(&host, "acme".into()).await?;
    assert!(!dir.exists());
    assert_eq!(rules(&host).await?, 0);
    assert!(credentials.read(slot).await.is_err());
    folder(host.state(), "acme", MANIFEST)?;
    let again = host.call(async |actor| acme(actor).await);
    assert!(again.await?.kept == Kept::default());
    Ok(())
}
