#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod body;
mod computer;
mod desktop;
mod network;
#[cfg(target_os = "linux")]
mod observe_linux;
mod onboarding;
mod plugins;
mod provider_choices;
mod renderer;
mod renderer_behavior;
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
    /// Store desktop preferences and avatar layout in this directory.
    #[arg(long, value_name = "DIRECTORY")]
    config_dir: Option<PathBuf>,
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
    stop_host_on_exit: bool,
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
            stop_host_on_exit: true,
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

/// Everything the host is asked to grant this device.
fn device_capabilities(
    local: &Local,
    workspace: Option<&workspace::Workspace>,
) -> Vec<w::Capability> {
    let mut capabilities = Vec::new();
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
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let dirs = ProjectDirs::from("", "", "ene").context("cannot locate user directories")?;
    let config = args
        .config_dir
        .as_deref()
        .unwrap_or_else(|| dirs.config_local_dir())
        .join("desktop-v2.json");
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
    let frame = std::sync::Arc::new(ene_client_core::frame::AvatarFrameState::default());
    #[cfg(target_os = "linux")]
    runtime.spawn(renderer::watch_lock(frame.clone(), stop.clone()));
    let (renderer, overlay_joined) = {
        let _runtime = runtime.enter();
        match Renderer::launch(
            config.with_file_name("avatar-layout.json"),
            frame.clone(),
            paths.assets.clone(),
            stop.clone(),
            desktop_events.clone(),
            interactions,
        ) {
            Ok((renderer, joined)) => (Some(renderer), Some(joined)),
            Err(error) => {
                tracing::warn!(%error, "avatar overlay unavailable");
                (None, None)
            }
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
    let capabilities = device_capabilities(&local, workspace.as_ref());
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
        connection_override: args.connection.is_some(),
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
    let network_config = config.clone();
    let (network_finished, network_joined) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        network.run(requests, updates, network_config).await;
        let _signalled = network_finished.send(());
    });
    let tray = tray::start(runtime.handle(), stop.clone(), desktop_events);
    desktop::open(desktop::DesktopInit {
        actions,
        updates: incoming,
        renderer,
        config,
        local,
        managed_host,
        events: voice_events,
        frame,
        tray_actions,
        open_settings: args.open_settings,
    });
    stop.cancel();
    // Joining the tray thread is what removes the icon from the shell.
    drop(tray);
    if let Some(joined) = overlay_joined {
        let _finished = joined.recv_timeout(std::time::Duration::from_secs(3));
    }
    let _finished = network_joined.recv_timeout(std::time::Duration::from_secs(6));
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
            "ene-client",
            "--client-id",
            "device-1",
            "--client-name",
            "Desk",
            "--local-host",
            "/opt/ene/ene-host",
            "--model",
            "/assets/ENE.vrm",
            "--config-dir",
            "scratch/desktop",
            "--open-settings",
        ])?;
        assert_eq!(args.client_id.as_deref(), Some("device-1"));
        assert_eq!(args.client_name, "Desk");
        assert!(args.local_host.is_some());
        assert!(args.model.is_some());
        assert_eq!(
            args.config_dir.as_deref(),
            Some(Path::new("scratch/desktop"))
        );
        assert!(args.open_settings);
        let default = Args::try_parse_from(["ene-client"])?;
        assert_eq!(default.client_name, "Desktop");
        assert!(!default.open_settings);
        assert!(default.config_dir.is_none());
        assert!(default.local_host.is_none() && default.model.is_none());
        Ok(())
    }

    #[test]
    fn a_client_id_override_replaces_the_stored_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let stored = Local::load(&path)?.id;
        let args = Args::try_parse_from(["ene-client", "--client-id", "device-2"])?;
        assert_eq!(local_settings(&args, &path)?.id, "device-2");
        let blank = Args::try_parse_from(["ene-client", "--client-id", "  "])?;
        assert_eq!(local_settings(&blank, &path)?.id, stored);
        Ok(())
    }
}
