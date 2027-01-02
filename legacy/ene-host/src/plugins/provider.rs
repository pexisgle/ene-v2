//! Where the providers of the plugins answer: at the address the manifest names,
//! once the program it brings listens there.

use super::{
    Installed, Plugins, environment,
    manifest::{PORT, Provider, Server, fields},
    receiver,
};
use crate::{
    credentials::Credentials,
    error::{Reason, reject},
    running::{Running, Slot},
};
use anyhow::Result;
use ene_rpc::{PluginProvider, SettingField};
use ene_sidecar::{
    process::{self, Child},
    template,
};
use std::time::{Duration, Instant};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

/// How long a program may take to listen: one that loads a model from a slow disk
/// takes minutes.
const START_TIMEOUT: Duration = Duration::from_secs(300);
const START_POLL: Duration = Duration::from_millis(50);

/// The program of one provider, and the port it listens on.
pub(super) struct Program {
    child: Child,
    port: u16,
}

impl Running for Program {
    async fn stop(self) {
        self.child.stop().await;
    }
}

impl Plugins {
    /// What a voice of the provider's speech models may say, as the plugin
    /// declares it.
    pub(crate) async fn voice(&self, at: &PluginProvider) -> Result<Vec<SettingField>> {
        Ok(fields(&self.provider(at).await?.1.voice))
    }

    /// The address a provider answers at, its program started when it brings one
    /// that does not run yet.
    pub(crate) async fn reach(
        &self,
        credentials: &Credentials,
        at: &PluginProvider,
    ) -> Result<String> {
        let slot = receiver(&at.plugin_id, Some(&at.provider));
        let slot = self.0.programs.slot(&slot);
        let mut running = slot.hold().await?;
        let (plugin, provider) = self.provider(at).await?;
        if !plugin.filled_in() {
            return Err(reject(Reason::IncompleteConnection));
        }
        let mut values = plugin.values();
        if let Some(server) = &provider.server {
            if let Some(gone) = running.take_if(|program| !program.child.running()) {
                tracing::warn!(plugin_id = %plugin.id(), port = gone.port, "a provider stopped");
            }
            if running.is_none() {
                *running = Some(start(credentials, &plugin, server, &slot).await?);
            }
            let port = running.as_ref().map(|program| program.port.to_string());
            values.extend(port.map(|port| (PORT.to_owned(), port)));
        }
        Ok(template::fill(&provider.endpoint, &values))
    }

    /// The provider `at` names and the plugin that declares it, which has to be
    /// enabled.
    async fn provider(&self, at: &PluginProvider) -> Result<(Installed, Provider)> {
        let plugin = self.find(&at.plugin_id).await?;
        let plugin = plugin.ok_or_else(|| reject(Reason::ProviderNotFound))?;
        if !plugin.enabled() {
            return Err(reject(Reason::ProviderDisabled));
        }
        let mut declared = plugin.manifest.providers.iter();
        let provider = declared.find(|provider| provider.id == at.provider);
        let provider = provider.ok_or_else(|| reject(Reason::ProviderNotFound))?;
        let provider = provider.clone();
        Ok((plugin, provider))
    }
}

/// Starts a provider's program on a port of its own, and waits until it listens
/// or its `slot` was stopped.
async fn start(
    credentials: &Credentials,
    plugin: &Installed,
    server: &Server,
    slot: &Slot<Program>,
) -> Result<Program> {
    let port = process::free_port()?;
    let mut values = plugin.values();
    values.insert(PORT.into(), port.to_string());
    let command = server.launch(&plugin.dir, &values)?;
    let env = environment(credentials, &command, &plugin.kept.secrets).await?;
    let mut child = process::start(crate::connection::program(&command, env))?;
    let started = Instant::now();
    let listens = async || {
        let connecting = TcpStream::connect(("127.0.0.1", port));
        matches!(timeout(START_POLL, connecting).await, Ok(Ok(_)))
    };
    while !listens().await {
        if slot.stopped() || !child.running() || started.elapsed() > START_TIMEOUT {
            child.stop().await;
            return Err(reject(Reason::ServerStartFailed));
        }
        sleep(START_POLL).await;
    }
    Ok(Program { child, port })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, child, connection_to, holds, plugin_provider, until};
    use anyhow::{Context as _, bail};
    use axum::{
        Json, Router,
        http::{HeaderMap, header},
        routing::get,
    };
    use ene_rpc::{Connection, model_selection::Role};
    use serde_json::json;
    use tokio::net::TcpListener;

    /// A server that offers what it was started with as its models, and ends when
    /// it is asked for anything else.
    #[tokio::test]
    #[ignore = "the program of another test"]
    async fn server() -> Result<()> {
        let Some(told) = child::told() else {
            return Ok(());
        };
        let [port, device] = &told[..] else {
            bail!("a port and a device");
        };
        let known = [
            std::process::id().to_string(),
            device.clone(),
            std::env::var("KEY")?,
        ];
        let models = async move |headers: HeaderMap| {
            let key = headers[header::AUTHORIZATION].to_str().unwrap();
            let ids = known.iter().map(String::as_str).chain([key]);
            let models = ids.map(|id| json!({"id": id, "object": "model"}));
            Json(json!({"data": models.collect::<Vec<_>>()}))
        };
        let end = async || std::process::exit(1);
        let app = Router::new().route("/v1/models", get(models));
        let listener = TcpListener::bind(("127.0.0.1", port.parse()?)).await?;
        axum::serve(listener, app.fallback(end)).await?;
        Ok(())
    }

    /// A provider's program is started once, on a port and with the settings of
    /// its plugin, answers as any server of its kind does, and is started again
    /// when it has ended.
    #[tokio::test]
    async fn a_provider_answers_from_the_program_its_plugin_brings() -> Result<()> {
        let actor = TestActor::new().await?;
        let folder = actor.state.join("plugins/acme");
        std::fs::create_dir_all(&folder)?;
        let mut command = child::command(concat!(module_path!(), "::server"));
        command.extend(["${port}", "${user_config.device}"].map(str::to_owned));
        let manifest = json!({
            "id": "acme", "name": "Acme",
            "user_config": {"device": {"title": "Device", "default": "gpu"}},
            "providers": [{
                "id": "tts", "name": "TTS", "kinds": ["synthesis"], "api": "openai",
                "endpoint": "http://127.0.0.1:${port}/v1",
                "server": {
                    "command": command,
                    "env": {"KEY": "on-${user_config.device}"},
                },
            }],
        });
        std::fs::write(folder.join("plugin.json"), manifest.to_string())?;
        let host = &actor.host;
        // Nobody reaches a plugin that is switched off.
        let connection = Connection {
            credential: Some(ene_rpc::connection::Credential::Env("PATH".into())),
            ..connection_to(
                "speech",
                plugin_provider("openai-compatible", "acme", "tts"),
            )
        };
        let list = || host.models.list(Role::Synthesis, connection.clone());
        assert!(list().await.is_err());

        host.plugins.keep_enabled("acme").await?;
        let (first, second) = tokio::try_join!(list(), list())?;
        assert_eq!(first, second, "one program answers both");
        let told: Vec<&str> = first.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(&told[1..3], ["gpu", "on-gpu"]);
        let key = format!("Bearer {}", std::env::var("PATH")?);
        assert_eq!(told[3], key);

        let at = connection.model().and_then(|model| model.plugin());
        let at = at.context("a provider of the plugin")?;
        let address = host.plugins.reach(&host.credentials, at).await?;
        let _ended = reqwest::get(format!("{address}/end")).await;
        let again = until(async || {
            let listed = list().await.ok();
            Ok(listed.filter(|again| again[0].id != first[0].id))
        });
        again.await.context("no other program answered")?;
        Ok(())
    }

    /// A plugin that stops does not wait for a program that is still starting.
    #[tokio::test]
    async fn a_start_ends_with_its_plugin() -> Result<()> {
        let actor = TestActor::new().await?;
        let folder = actor.state.join("plugins/acme");
        std::fs::create_dir_all(&folder)?;
        // It listens, but not where it was told to.
        let mut command = child::command(concat!(module_path!(), "::server"));
        command.extend(["0", "gpu"].map(str::to_owned));
        let manifest = json!({
            "id": "acme", "name": "Acme",
            "providers": [{
                "id": "tts", "name": "TTS", "kinds": ["synthesis"], "api": "openai",
                "endpoint": "http://127.0.0.1:${port}/v1",
                "server": {"command": command, "env": {"KEY": "none"}},
            }],
        });
        std::fs::write(folder.join("plugin.json"), manifest.to_string())?;
        let plugins = &actor.host.plugins;
        plugins.keep_enabled("acme").await?;
        let at = PluginProvider {
            plugin_id: "acme".into(),
            provider: "tts".into(),
            ..Default::default()
        };
        let programs = &plugins.0.programs;
        let stopping = async {
            let slot = programs.slot("plugin/acme.tts");
            let held = async || timeout(START_POLL, slot.hold()).await.is_err();
            holds(async || Ok(held().await)).await?;
            programs.stop("plugin/acme").await;
            anyhow::Ok(())
        };
        let (reached, stopped) =
            tokio::join!(plugins.reach(&actor.host.credentials, &at), stopping);
        stopped?;
        assert!(reached.is_err());
        Ok(())
    }
}
