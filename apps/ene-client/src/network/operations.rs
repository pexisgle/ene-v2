use super::*;

/// Reads a finite coordinate or angle from the capability arguments.
fn number(args: &Value, key: &str) -> Result<f32> {
    let value = args
        .get(key)
        .and_then(Value::as_f64)
        .with_context(|| format!("{key} is required"))?;
    let value = value as f32;
    ensure!(value.is_finite(), "{key} must be finite");
    Ok(value)
}

/// The motion asset for a preset name, and whether it holds a posture.
pub(crate) fn motion_asset(assets: &Path, name: &str) -> Result<(String, bool)> {
    let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
    let file = match normalized.as_str() {
        "idle" => "idle-breath",
        "look-around" => "idle-look-around",
        "adjust-posture" => "guarded-idle",
        "nod" => "acknowledge",
        "tilt-head" => "task-think",
        "stretch" => "break-stretch",
        "wave" => "welcome-back",
        "bow" => "polite-bow",
        "goodbye" => "goodbye-wave",
        "peek" => "peek-curious",
        "surprised" => "tap-surprise",
        "shy" => "shy-fidget",
        "cheer" => "cheer-encourage",
        "sit" | "sit-idle" => "perch-idle",
        "sit-swing-legs" => "perch-kick",
        "sit-wave" => "perch-greet",
        "listen" => "listen-active",
        "explain" => "speak-explain",
        "shake-head" => "disagree",
        other => other,
    };
    ensure!(
        !file.is_empty()
            && file
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "invalid motion name"
    );
    let looping = matches!(
        file,
        "idle-breath"
            | "idle-sway"
            | "idle-hands-behind"
            | "music-groove"
            | "perch-idle"
            | "perch-kick"
            | "drag-held"
    );
    let path = crate::renderer::normalize_path(&assets.join("vrma").join(format!("{file}.vrma")))
        .context("motion asset not found")?;
    Ok((path, looping))
}

fn motion(character: String, args: &Value, assets: &Path) -> Result<Body> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .context("gesture name missing")?;
    let (motion, looping) = motion_asset(assets, name)?;
    Ok(Body::Motion {
        character,
        motion: Some(motion),
        looping,
    })
}

/// Direct gaze: explicit angles, or `reset` to hand control back to animation.
fn look_at(character: String, args: &Value) -> Result<Body> {
    let reset = args.get("reset").and_then(Value::as_bool).unwrap_or(false);
    let (yaw_deg, pitch_deg) = if reset {
        (None, None)
    } else {
        let yaw = number(args, "yaw_deg")?;
        let pitch = number(args, "pitch_deg")?;
        ensure!(
            (-90.0..=90.0).contains(&yaw),
            "yaw_deg must be in [-90, 90]"
        );
        ensure!(
            (-60.0..=60.0).contains(&pitch),
            "pitch_deg must be in [-60, 60]"
        );
        (Some(yaw), Some(pitch))
    };
    Ok(Body::LookAt {
        character,
        yaw_deg,
        pitch_deg,
    })
}

fn perch(character: String, args: &Value) -> Result<Body> {
    let x = number(args, "x")?;
    let y = number(args, "y")?;
    let monitor = args
        .get("monitor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(Body::Place {
        character,
        monitor,
        position: [x, y],
        follow_foreground: args
            .get("follow_window")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// The resting posture a perch asks for, if any.
fn perch_posture(character: &str, args: &Value, assets: &Path) -> Result<Option<Body>> {
    let Some(posture) = args.get("posture").and_then(Value::as_str) else {
        return Ok(None);
    };
    let (motion, looping) = motion_asset(assets, posture)?;
    Ok(Some(Body::Motion {
        character: character.to_owned(),
        motion: Some(motion),
        looping,
    }))
}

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
            let character = command.companion_id.clone();
            let body = match command.capability.as_str() {
                "body.expression" => {
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .context("gesture name missing")?;
                    Body::Expression {
                        character,
                        name: (name != "neutral").then(|| name.to_owned()),
                    }
                }
                "body.look_at" => look_at(character, &args)?,
                "body.perch" => {
                    ensure!(
                        renderer.command(perch(character.clone(), &args)?).await?,
                        "renderer rejected the request"
                    );
                    if let Some(posture) = perch_posture(&character, &args, &self.assets)? {
                        ensure!(
                            renderer.command(posture).await?,
                            "renderer rejected the request"
                        );
                    }
                    return Ok(None);
                }
                "body.motion" => motion(character, &args, &self.assets)?,
                capability => {
                    let plugin = self
                        .plugins
                        .iter()
                        .find(|plugin| plugin.serves_body(capability))
                        .context("capability unsupported")?;
                    plugin
                        .body(&command, device, args, &self.assets, &self.stop)
                        .await?
                }
            };
            ensure!(
                renderer.command(body).await?,
                "renderer rejected the request"
            );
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
