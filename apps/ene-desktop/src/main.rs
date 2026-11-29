#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod computer;
mod desktop;
mod network;
#[cfg(target_os = "linux")]
mod observe_linux;
mod onboarding;
mod plugins;
mod provider_choices;
mod renderer;
mod settings;
mod sound;
mod tray;
mod ui;
mod window;
mod workspace;

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use ene_rpc as w;
use network::{Network, id};
use renderer::Renderer;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "ene desktop companion")]
struct Args {
    #[arg(long, env = "ENE_HOST_CONNECTION")]
    connection: Option<PathBuf>,
    #[arg(long, env = "ENE_DESKTOP_RENDERER")]
    avatar: Option<PathBuf>,
    #[arg(long, env = "ENE_DESKTOP_ASSETS")]
    assets: Option<PathBuf>,
    /// Registered client ID, instead of the generated one.
    #[arg(long, env = "ENE_DESKTOP_CLIENT_ID")]
    client_id: Option<String>,
    /// Display name this device registers with.
    #[arg(long, env = "ENE_DESKTOP_CLIENT_NAME", default_value = "Desktop")]
    client_name: String,
    /// Start this `ene-host` binary beside the desktop.
    #[arg(long, env = "ENE_DESKTOP_LOCAL_HOST")]
    local_host: Option<PathBuf>,
    /// Render this VRM for every companion instead of the character's avatar.
    #[arg(long, env = "ENE_DESKTOP_MODEL")]
    model: Option<PathBuf>,
    /// Open the settings window on launch.
    #[arg(long)]
    open_settings: bool,
    #[arg(long)]
    plugin: Vec<PathBuf>,
    #[arg(long)]
    allow_input: bool,
    #[arg(long)]
    connect_only: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Local {
    id: String,
    eyes: bool,
    input: bool,
    speaker: bool,
    plugins: Vec<PathBuf>,
    workspace: Option<PathBuf>,
    avatar_scale: f32,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            id: id(),
            eyes: false,
            input: false,
            speaker: true,
            plugins: Vec::new(),
            workspace: None,
            avatar_scale: 100.0,
        }
    }
}

impl Local {
    fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid desktop settings"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let local = Self::default();
                let mut staged = tempfile::NamedTempFile::new_in(
                    path.parent().context("desktop config path missing")?,
                )?;
                serde_json::to_writer(&mut staged, &local)?;
                staged.as_file().sync_all()?;
                match staged.persist_noclobber(path) {
                    Ok(_) => Ok(local),
                    Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        serde_json::from_slice(&std::fs::read(path)?)
                            .context("invalid desktop settings")
                    }
                    Err(error) => Err(error.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut staged =
            tempfile::NamedTempFile::new_in(path.parent().context("desktop config path missing")?)?;
        serde_json::to_writer(&mut staged, self)?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
        Ok(())
    }
}

/// Where the desktop looks for its host, renderer and assets.
struct Paths {
    discovery: PathBuf,
    local_host: Option<PathBuf>,
    assets: PathBuf,
    avatar: PathBuf,
    model: Option<PathBuf>,
}

impl Paths {
    fn resolve(args: &Args, dirs: &ProjectDirs) -> Result<Self> {
        let using_default = args.connection.is_none();
        let discovery = args
            .connection
            .clone()
            .or_else(|| {
                std::env::var_os("ENE_DEV_HOST_DIR")
                    .map(|dir| PathBuf::from(dir).join("runtime/connection.json"))
            })
            .unwrap_or_else(|| {
                dirs.runtime_dir()
                    .map_or_else(|| dirs.cache_dir().join("runtime"), PathBuf::from)
                    .join("connection.json")
            });
        let exe = std::env::current_exe()?;
        let sibling = exe.parent().context("executable directory missing")?;
        let host_exe = sibling.join(format!("ene-host{}", std::env::consts::EXE_SUFFIX));
        let local_host = args.local_host.clone().or_else(|| {
            (using_default && !args.connect_only && host_exe.is_file()).then_some(host_exe)
        });
        let assets = args.assets.clone().unwrap_or_else(|| {
            let packaged = sibling.join("assets");
            [
                packaged,
                sibling.join("../share/ene/assets"),
                PathBuf::from("/usr/local/share/ene/assets"),
                PathBuf::from("/usr/share/ene/assets"),
                PathBuf::from("assets"),
            ]
            .into_iter()
            .find(|path| path.join("vrma").is_dir())
            .unwrap_or_else(|| PathBuf::from("assets"))
        });
        let avatar = args
            .avatar
            .clone()
            .unwrap_or_else(|| sibling.join(format!("ene-avatar{}", std::env::consts::EXE_SUFFIX)));
        let model = args.model.clone().filter(|path| {
            let usable = path.is_file();
            if !usable {
                tracing::warn!(model = %path.display(), "avatar model override is not a file");
            }
            usable
        });
        Ok(Self {
            discovery,
            local_host,
            assets,
            avatar,
            model,
        })
    }
}

/// The settings the desktop keeps for itself, with the CLI overrides applied.
fn local_settings(args: &Args, config: &Path) -> Result<Local> {
    let mut local = Local::load(config)?;
    if let Some(client_id) = args
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        client_id.clone_into(&mut local.id);
    }
    Ok(local)
}

/// The gaze capability, declared only when a renderer can honour it.
fn look_at_capability() -> w::Capability {
    w::Capability {
        name: "body.look_at".into(),
        description: "Direct the avatar's eye gaze using yaw/pitch degrees, or reset to neutral."
            .into(),
        schema_json: serde_json::json!({
            "type": "object",
            "properties": {
                "yaw_deg": {
                    "type": "number", "minimum": -90, "maximum": 90,
                    "description": "Horizontal gaze angle in degrees (+left, -right).",
                },
                "pitch_deg": {
                    "type": "number", "minimum": -60, "maximum": 60,
                    "description": "Vertical gaze angle in degrees (+up, -down).",
                },
                "reset": {
                    "type": "boolean",
                    "description": "When true, clears any gaze override back to animation/neutral.",
                },
            },
            "additionalProperties": false,
        })
        .to_string(),
        ..Default::default()
    }
}

/// The perch capability: a logical screen position with an optional posture.
fn perch_capability() -> w::Capability {
    w::Capability {
        name: "body.perch".into(),
        description: "Move the avatar to logical screen coordinates (e.g. a window edge) and \
                      optionally sit."
            .into(),
        schema_json: serde_json::json!({
            "type": "object",
            "properties": {
                "x": {"type": "number", "description": "Logical X coordinate on the monitor."},
                "y": {"type": "number", "description": "Logical Y coordinate on the monitor."},
                "monitor": {"type": ["string", "null"], "description": "Optional target monitor name."},
                "posture": {
                    "type": ["string", "null"],
                    "enum": ["sit_idle", "sit_swing_legs", "idle", null],
                    "description": "Optional resting posture to pair with the perch position.",
                },
            },
            "required": ["x", "y"],
            "additionalProperties": false,
        })
        .to_string(),
        ..Default::default()
    }
}

/// The motion and face capabilities of a device that has a renderer.
pub(crate) fn body_capabilities() -> Vec<w::Capability> {
    let motion_schema = r#"{"type":"object","properties":{"name":{"type":"string","enum":["idle","idle_sway","idle_hands_behind","look_around","adjust_posture","sleepy_nod","nod","tilt_head","stretch","wave","ask_question","task_complete","apologize","yawn","deep_breath","shrug","bow","goodbye","peek","beckon","head_pat","surprised","shy","happy_bounce","clap","cheer","music_groove","sit_idle","sit_swing_legs","sit_wave","drag_held","listen","explain","shake_head","aha"]}},"required":["name"],"additionalProperties":false}"#;
    let expression_schema = r#"{"type":"object","properties":{"name":{"type":"string","enum":["neutral","happy","angry","sad","relaxed","surprised"]}},"required":["name"],"additionalProperties":false}"#;
    vec![
        w::Capability {
            name: "body.motion".into(),
            description: "Play a full-body VRM animation preset on the companion avatar.".into(),
            schema_json: motion_schema.into(),
            presets: declared_presets(motion_schema),
            ..Default::default()
        },
        w::Capability {
            name: "body.expression".into(),
            description: "Set the facial expression preset on the companion avatar.".into(),
            schema_json: expression_schema.into(),
            presets: declared_presets(expression_schema),
            ..Default::default()
        },
        look_at_capability(),
        perch_capability(),
    ]
}

fn declared_presets(schema: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(schema)
        .ok()
        .and_then(|value| serde_json::from_value(value["properties"]["name"]["enum"].clone()).ok())
        .unwrap_or_default()
}

/// Everything the host is asked to grant this device.
fn device_capabilities(
    local: &Local,
    renderer_up: bool,
    plugins: &[plugins::ClientPlugin],
    workspace: Option<&workspace::Workspace>,
) -> Vec<w::Capability> {
    let mut capabilities = Vec::new();
    if renderer_up {
        capabilities.extend(body_capabilities());
        capabilities.extend(plugins.iter().filter_map(plugins::ClientPlugin::capability));
    }
    if local.eyes && network::watch_supported() {
        capabilities.push(network::watch_capability());
    }
    if local.input && computer::available() {
        capabilities.push(computer::capability());
    }
    if let Some(workspace) = workspace {
        capabilities.extend(workspace.specs());
    }
    capabilities
}

fn main() -> Result<()> {
    let args = Args::parse();
    let _subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .try_init();
    let dirs = ProjectDirs::from("", "", "ene").context("cannot locate user directories")?;
    let config = dirs.config_local_dir().join("desktop-v2.json");
    std::fs::create_dir_all(config.parent().context("desktop config path missing")?)?;
    let mut local = local_settings(&args, &config)?;
    let paths = Paths::resolve(&args, &dirs)?;
    let stop = CancellationToken::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    let (desktop_events, tray_actions) = mpsc::channel(16);
    let (interactions, perception) = mpsc::unbounded_channel();
    let renderer = {
        let _runtime = runtime.enter();
        if paths.avatar.is_file() {
            match Renderer::spawn(
                &paths.avatar,
                &paths.assets,
                &config.with_file_name("avatar-layout.json"),
                stop.clone(),
                desktop_events.clone(),
                interactions,
            ) {
                Ok(renderer) => Some(renderer),
                Err(_) => {
                    tracing::warn!("avatar renderer unavailable");
                    None
                }
            }
        } else {
            None
        }
    };
    local.plugins.extend(args.plugin.iter().cloned());
    local.plugins.sort();
    local.plugins.dedup();
    let (plugins, plugin_notice) = match plugins::ClientPlugin::load(&local.plugins) {
        Ok(plugins) => (plugins, None),
        Err(_) => (
            Vec::new(),
            Some("端末プラグインを読み込めません。設定を確認してください。"),
        ),
    };
    local.input |= args.allow_input;
    let workspace = workspace::Workspace::probe(local.workspace.as_deref());
    let capabilities =
        device_capabilities(&local, renderer.is_some(), &plugins, workspace.as_ref());
    let device = w::Device {
        id: local.id.clone(),
        label: args.client_name.clone(),
        capabilities,
        eyes_enabled: local.eyes,
        ..Default::default()
    };
    let (actions, requests) = mpsc::channel(64);
    let (updates, incoming) = mpsc::channel(96);
    let (voice_events, voice_audio) = mpsc::unbounded_channel();
    if let Some(notice) = plugin_notice {
        let _sent = updates.try_send(network::Update::Notice(notice.into()));
    }
    let managed_host = paths.local_host.is_some();
    let network = Network {
        discovery: paths.discovery,
        remote_config: network::remote_path(&config),
        local_host: paths.local_host,
        assets: paths.assets,
        device,
        renderer: renderer.clone(),
        plugins: plugins.into(),
        plugin_paths: local.plugins.clone(),
        stop: stop.clone(),
        speaker: local.speaker,
        avatar_scale: local.avatar_scale,
        avatar_model: paths.model,
        workspace: workspace.map(std::sync::Arc::new),
        voice: Some(voice_audio),
        perception: renderer.is_some().then_some(perception),
        watch: network::WatchState::default(),
    };
    runtime.spawn(network.run(requests, updates));
    let handle = runtime.handle().clone();
    let tray = tray::start(&runtime, stop.clone(), desktop_events);
    desktop::open(desktop::DesktopInit {
        actions,
        updates: incoming,
        renderer,
        config,
        local,
        managed_host,
        events: voice_events,
        runtime: handle,
        resident: tray.resident(),
        tray_actions,
        open_settings: args.open_settings,
    });
    stop.cancel();
    // Joining the tray thread is what removes the icon from the shell.
    drop(tray);
    runtime.shutdown_timeout(std::time::Duration::from_secs(3));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_install_reuses_its_device_id_before_preferences_are_changed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let initial = Local::load(&path)?;
        let restarted = Local::load(&path)?;
        assert_eq!(initial.id, restarted.id);
        Ok(())
    }

    #[test]
    fn the_restored_flags_parse() -> Result<()> {
        let args = Args::try_parse_from([
            "ene-desktop",
            "--client-id",
            "device-1",
            "--client-name",
            "Desk",
            "--local-host",
            "/opt/ene/ene-host",
            "--model",
            "/assets/ENE.vrm",
            "--open-settings",
        ])?;
        assert_eq!(args.client_id.as_deref(), Some("device-1"));
        assert_eq!(args.client_name, "Desk");
        assert!(args.local_host.is_some());
        assert!(args.model.is_some());
        assert!(args.open_settings);
        let default = Args::try_parse_from(["ene-desktop"])?;
        assert_eq!(default.client_name, "Desktop");
        assert!(!default.open_settings);
        assert!(default.local_host.is_none() && default.model.is_none());
        Ok(())
    }

    #[test]
    fn a_client_id_override_replaces_the_stored_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let stored = Local::load(&path)?.id;
        let args = Args::try_parse_from(["ene-desktop", "--client-id", "device-2"])?;
        assert_eq!(local_settings(&args, &path)?.id, "device-2");
        let blank = Args::try_parse_from(["ene-desktop", "--client-id", "  "])?;
        assert_eq!(local_settings(&blank, &path)?.id, stored);
        Ok(())
    }

    #[test]
    fn the_avatar_capabilities_are_object_schemas() {
        for capability in [look_at_capability(), perch_capability()] {
            let schema: serde_json::Value =
                serde_json::from_str(&capability.schema_json).expect("schema JSON");
            assert_eq!(schema["type"], "object", "{}", capability.name);
            assert_eq!(schema["additionalProperties"], false, "{}", capability.name);
        }
        let names: Vec<_> = body_capabilities()
            .into_iter()
            .map(|capability| capability.name)
            .collect();
        assert_eq!(
            names,
            [
                "body.motion",
                "body.expression",
                "body.look_at",
                "body.perch"
            ]
        );
    }
}
