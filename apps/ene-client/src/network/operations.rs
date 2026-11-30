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
        frame: &mut Option<crate::computer::Frame>,
    ) -> w::DeviceResult {
        if command.capability.starts_with(crate::workspace::PREFIX) {
            return self.execute_file(command, device).await;
        }
        let result = async {
            let args: Value = serde_json::from_str(&command.arguments_json)?;
            if command.capability == "desktop.input" {
                ensure!(
                    self.device
                        .capabilities
                        .iter()
                        .any(|cap| cap.name == command.capability),
                    "desktop input disabled"
                );
                return crate::computer::execute(frame, command.run_id.clone(), args).await;
            }
            if command.capability == "eye.watch" {
                ensure!(self.device.eyes_enabled, "the eyes are off");
                ensure!(
                    super::observation::supported(),
                    "this platform cannot watch windows"
                );
                *self.watch.lock() = super::observation::Watch::parse(&args)?;
                return Ok(None);
            }
            let renderer = self.renderer.as_ref().context("renderer unavailable")?;
            let commands = body::commands(
                &command.capability,
                &command.companion_id,
                &args,
                &self.assets,
            )?;
            let commands = if let Some(commands) = commands {
                commands
            } else {
                let plugin = self
                    .plugins
                    .iter()
                    .find(|plugin| plugin.serves_body(&command.capability))
                    .context("capability unsupported")?;
                vec![
                    plugin
                        .body(&command, device, args, &self.assets, &self.stop)
                        .await?,
                ]
            };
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

    async fn execute_file(&self, command: w::DeviceOperation, device: &str) -> w::DeviceResult {
        use base64::Engine as _;
        let result = async {
            let workspace = self.workspace.clone().context("workspace not configured")?;
            let args = serde_json::from_str(&command.arguments_json)?;
            let mut output = workspace.run(&command.capability, args).await?;
            let frame = if let Some(encoded) = output
                .as_object_mut()
                .and_then(|object| object.remove("image_base64"))
            {
                let encoded = encoded.as_str().context("invalid image data")?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
                let mut reader =
                    image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(8192);
                limits.max_image_height = Some(8192);
                reader.limits(limits);
                Some(crate::computer::encode(reader.decode()?.into_rgb8())?)
            } else {
                None
            };
            Ok::<_, anyhow::Error>((output.to_string(), frame))
        }
        .await;
        match result {
            Ok((output, frame)) => {
                let mut result = device_result(command, device, Ok(frame));
                result.result_json = output;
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
