use super::*;
use crate::body;

pub(super) struct Executor {
    device: w::Device,
    renderer: Option<Renderer>,
    plugins: std::sync::Arc<[crate::plugins::ClientPlugin]>,
    assets: PathBuf,
    workspace: Option<std::sync::Arc<crate::workspace::Workspace>>,
    watch: WatchState,
    stop: CancellationToken,
}

impl From<&Network> for Executor {
    fn from(network: &Network) -> Self {
        Self {
            device: network.device.clone(),
            renderer: network.renderer.clone(),
            plugins: network.plugins.clone(),
            assets: network.assets.clone(),
            workspace: network.workspace.clone(),
            watch: network.watch.clone(),
            stop: network.stop.clone(),
        }
    }
}

impl Executor {
    pub(super) async fn execute(
        &self,
        command: w::DeviceOperation,
        device: &str,
    ) -> w::DeviceResult {
        if command.capability.starts_with(crate::workspace::PREFIX) {
            return self.execute_file(command, device).await;
        }
        if let Some(plugin) = self
            .plugins
            .iter()
            .find(|plugin| plugin.serves(&command.capability))
        {
            return self.execute_plugin(plugin, command, device).await;
        }
        let result = async {
            let args: Value = serde_json::from_str(&command.arguments_json)?;
            if command.capability == "eye.watch" {
                ensure!(
                    super::session::device_can_watch(&self.device),
                    "the eyes are off or this platform cannot watch windows"
                );
                *self.watch.lock() = super::observation::Watch::parse(args)?;
                return Ok(None);
            }
            let renderer = self.renderer.as_ref().context("renderer unavailable")?;
            let commands = body::commands(
                &command.capability,
                &command.companion_id,
                &args,
                &self.assets,
            )?;
            let commands = commands.context("capability unsupported")?;
            for body in commands {
                ensure!(
                    renderer.command(body).await?,
                    "renderer rejected the request"
                );
            }
            Ok(None)
        }
        .await;
        device_result(command, device, result)
    }

    /// Runs a plugin tool; its result is what the plugin returned.
    async fn execute_plugin(
        &self,
        plugin: &crate::plugins::ClientPlugin,
        command: w::DeviceOperation,
        device: &str,
    ) -> w::DeviceResult {
        let result = async {
            let args: Value = serde_json::from_str(&command.arguments_json)?;
            plugin
                .run_tool(&command.capability, args, &command.companion_id, &self.stop)
                .await
        }
        .await;
        let value = match &result {
            Ok(value) => Some(value.to_string()),
            Err(_) => None,
        };
        let mut reply = device_result(command, device, result.map(|_| None));
        if let Some(value) = value {
            reply.result_json = value;
        }
        reply
    }

    async fn execute_file(&self, command: w::DeviceOperation, device: &str) -> w::DeviceResult {
        let result = async {
            let workspace = self.workspace.clone().context("workspace not configured")?;
            let args = serde_json::from_str(&command.arguments_json)?;
            workspace.run(&command.capability, args).await
        }
        .await;
        match result {
            Ok(output) => {
                let mut result = device_result(command, device, Ok(output.frame));
                result.result_json = output.metadata.to_string();
                result
            }
            Err(error) => device_result(command, device, Err(error)),
        }
    }
}

pub(super) fn device_result(
    command: w::DeviceOperation,
    device: &str,
    result: Result<Option<w::ScreenFrame>>,
) -> w::DeviceResult {
    let (outcome, result_json, frame) = match result {
        Ok(frame) => (
            w::Outcome::Completed,
            frame
                .as_ref()
                .map_or_else(
                    || json!({"applied":true}),
                    |frame| json!({"frame_id":frame.id,"width":frame.width,"height":frame.height}),
                )
                .to_string(),
            frame,
        ),
        Err(error) => {
            let uncertain = error.is::<crate::computer::UncertainInput>();
            let outcome = if uncertain {
                w::Outcome::Unknown
            } else {
                w::Outcome::Failed
            };
            let reason = error.to_string();
            (
                outcome,
                json!({
                    "status": if uncertain { "OUTCOME_UNCERTAIN" } else { "FAILED" },
                    "reason": reason.chars().take(400).collect::<String>(),
                })
                .to_string(),
                None,
            )
        }
    };
    w::DeviceResult {
        device_id: device.into(),
        generation: command.generation,
        operation_id: command.id,
        outcome: outcome.into(),
        result_json,
        frame: frame.into(),
        ..Default::default()
    }
}
