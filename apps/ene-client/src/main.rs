#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod body;
mod computer;
mod desktop;
mod network;
mod onboarding;
mod overlay;
mod plugins;
mod settings;
mod sound;
mod ui;
mod window;
mod workspace;

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use ene_rpc as w;
use network::{Network, id};
use overlay::renderer::Renderer;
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
    /// Import a desktop plugin and enable it for this launch.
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    plugins: Vec<PathBuf>,
    desktop_plugins: plugins::Preferences,
    #[serde(skip)]
    plugin_rows: Vec<plugins::Row>,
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
            desktop_plugins: plugins::Preferences::default(),
            plugin_rows: Vec::new(),
            workspace: None,
            avatar_scale: 100.0,
        }
    }
}

impl Local {
    fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Self::parse(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let local = Self::default();
                // Another launch may have created the file while this one was
                // starting, in which case its device id wins.
                if create_json_atomic(path, &local)? {
                    Ok(local)
                } else {
                    Self::parse(&std::fs::read(path)?)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn restore_plugins(
        &mut self,
        roots: ene_plugin_runtime::PluginRoots,
        config: &Path,
        launch: &[PathBuf],
    ) -> Result<(plugins::Catalog, bool)> {
        let mut catalog = plugins::Catalog::new(roots, self.desktop_plugins.clone());
        let missing = catalog.restore(&self.plugins, false);
        if missing != self.plugins {
            self.desktop_plugins = catalog.preferences.clone();
            self.plugins = missing;
            self.save(config)?;
        }
        let missing_launch = catalog.restore(launch, true);
        Ok((
            catalog,
            !missing_launch.is_empty() || !self.plugins.is_empty(),
        ))
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("invalid desktop settings")
    }

    fn save(&self, path: &Path) -> Result<()> {
        write_json_atomic(path, self)
    }
}

/// Stages JSON beside `path`, so the rename that publishes it never crosses a
/// filesystem.
fn staging_file(path: &Path) -> Result<tempfile::NamedTempFile> {
    Ok(tempfile::NamedTempFile::new_in(
        path.parent().context("desktop config path missing")?,
    )?)
}

/// Replaces `path` with `value` through a durable rename.
fn write_json_atomic(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let mut file = staging_file(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Creates `path` with `value`, reporting `false` when it already existed.
fn create_json_atomic(path: &Path, value: &impl serde::Serialize) -> Result<bool> {
    let mut file = staging_file(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The overrides one launch passes, kept apart from [`Local`].
///
/// A flag describes this process only: it must never be written back to the
/// settings file, so the next launch starts from what the user chose there.
struct Overrides {
    connection: Option<PathBuf>,
    local_host: Option<PathBuf>,
    model: Option<PathBuf>,
    client_id: Option<String>,
    plugins: Vec<PathBuf>,
    input: bool,
    connect_only: bool,
}

impl Overrides {
    fn new(args: &Args) -> Self {
        let mut plugins = args.plugin.clone();
        plugins.sort();
        plugins.dedup();
        Self {
            connection: args.connection.clone(),
            local_host: args.local_host.clone(),
            model: args.model.clone(),
            client_id: args
                .client_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            plugins,
            input: args.allow_input,
            connect_only: args.connect_only,
        }
    }

    /// The device id this launch registers with.
    fn device_id(&self, local: &Local) -> String {
        self.client_id.clone().unwrap_or_else(|| local.id.clone())
    }
}

/// Where the desktop looks for its host, renderer and assets.
struct Paths {
    discovery: PathBuf,
    plugin_data: PathBuf,
    local_host: Option<PathBuf>,
    assets: PathBuf,
    model: Option<PathBuf>,
}

impl Paths {
    fn resolve(args: &Args, overrides: &Overrides, dirs: &ProjectDirs) -> Result<Self> {
        let using_default = overrides.connection.is_none();
        let discovery = overrides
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
        let local_host = overrides.local_host.clone().or_else(|| {
            (using_default && !overrides.connect_only && host_exe.is_file()).then_some(host_exe)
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
        let model = overrides.model.clone().filter(|path| {
            let usable = path.is_file();
            if !usable {
                tracing::warn!(model = %path.display(), "avatar model override is not a file");
            }
            usable
        });
        let plugin_data = args
            .config_dir
            .clone()
            .or_else(|| std::env::var_os("ENE_HOST_STATE_DIR").map(PathBuf::from))
            .or_else(|| {
                std::env::var_os("ENE_DEV_HOST_DIR").map(|p| PathBuf::from(p).join("state"))
            })
            .unwrap_or_else(|| dirs.state_dir().unwrap_or(dirs.data_local_dir()).to_owned());
        Ok(Self {
            discovery,
            plugin_data,
            local_host,
            assets,
            model,
        })
    }
}

#[allow(clippy::type_complexity)]
fn launch_renderer(
    runtime: &tokio::runtime::Runtime,
    (config, assets): (&Path, &Path),
    frame: &std::sync::Arc<overlay::core::frame::AvatarFrameState>,
    stop: &CancellationToken,
    desktop_events: &mpsc::Sender<ene_platform_os::tray::Action>,
    interactions: &tokio::sync::broadcast::Sender<overlay::renderer::AvatarTouch>,
) -> (Option<Renderer>, Option<std::sync::mpsc::Receiver<()>>) {
    let _runtime = runtime.enter();
    match Renderer::launch(
        config.with_file_name("avatar-layout.json"),
        frame.clone(),
        assets.to_path_buf(),
        stop,
        desktop_events.clone(),
        interactions.clone(),
    ) {
        Ok((renderer, joined)) => (Some(renderer), Some(joined)),
        Err(error) => {
            tracing::warn!(%error, "avatar overlay unavailable");
            (None, None)
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let overrides = Overrides::new(&args);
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
    let mut local = Local::load(&config)?;
    let paths = Paths::resolve(&args, &overrides, &dirs)?;
    let stop = CancellationToken::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    let (desktop_events, tray_actions) = mpsc::channel(16);
    let (interactions, _) = tokio::sync::broadcast::channel(32);
    let frame = std::sync::Arc::new(overlay::core::frame::AvatarFrameState::default());
    #[cfg(target_os = "linux")]
    runtime.spawn(overlay::renderer::watch_lock(frame.clone(), stop.clone()));
    let (renderer, overlay_joined) = launch_renderer(
        &runtime,
        (&config, &paths.assets),
        &frame,
        &stop,
        &desktop_events,
        &interactions,
    );
    let (updates, incoming) = mpsc::channel(96);
    let roots = ene_plugin_runtime::PluginRoots::for_data(&paths.plugin_data)?;
    let (plugin_catalog, missing) = local.restore_plugins(roots, &config, &overrides.plugins)?;
    let selected = runtime
        .block_on(plugin_catalog.resolve(&stop))
        .unwrap_or_else(|_| plugins::Selection {
            unavailable: true,
            ..Default::default()
        });
    if missing || selected.unavailable {
        let _sent = updates.try_send(network::Update::Notice(
            "一部の端末プラグインを読み込めません。設定を確認してください。".into(),
        ));
    }
    local.plugin_rows = selected.rows;
    let workspace = workspace::Workspace::probe(local.workspace.as_deref());
    let (access, permissions) = tokio::sync::watch::channel(network::DeviceAccess::new(
        local.eyes,
        local.input || overrides.input,
    ));
    let capabilities = workspace
        .as_ref()
        .map_or_else(Vec::new, workspace::Workspace::specs);
    let device = w::Device {
        id: overrides.device_id(&local),
        label: args.client_name.clone(),
        capabilities,
        eyes_enabled: local.eyes,
        ..Default::default()
    };
    let (actions, requests) = mpsc::channel(64);
    let (voice_events, voice_audio) = mpsc::unbounded_channel();
    let managed_host = paths.local_host.is_some();
    let network = Network {
        discovery: paths.discovery,
        connection_override: overrides.connection.is_some(),
        remote_config: network::remote_path(&config),
        local_host: paths.local_host,
        assets: paths.assets,
        device,
        access: permissions,
        renderer: renderer.clone(),
        plugins: selected.plugins.into(),
        plugin_catalog,
        stop: stop.clone(),
        speaker: local.speaker,
        avatar_scale: local.avatar_scale,
        avatar_model: paths.model,
        workspace: workspace.map(std::sync::Arc::new),
        voice: Some(voice_audio),
        perception: interactions,
        watch: network::WatchState::default(),
    };
    let network_config = config.clone();
    let (network_finished, network_joined) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        network.run(requests, updates, network_config).await;
        let _signalled = network_finished.send(());
    });
    let tray = ene_platform_os::tray::start(runtime.handle(), desktop_events);
    desktop::open(desktop::DesktopInit {
        actions,
        access,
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
    fn a_client_id_override_replaces_the_stored_id_for_one_launch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let stored = Local::load(&path)?.id;
        let override_args = Args::try_parse_from(["ene-client", "--client-id", "device-2"])?;
        let overrides = Overrides::new(&override_args);
        assert_eq!(overrides.device_id(&Local::load(&path)?), "device-2");
        let blank = Args::try_parse_from(["ene-client", "--client-id", "  "])?;
        assert_eq!(
            Overrides::new(&blank).device_id(&Local::load(&path)?),
            stored
        );
        // The override never reached the file the settings window saves.
        assert_eq!(Local::load(&path)?.id, stored);
        Ok(())
    }

    #[test]
    fn saving_the_settings_replaces_the_file_and_leaves_no_staging_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let mut local = Local::load(&path)?;
        local.avatar_scale = 140.0;
        local.save(&path)?;
        assert_eq!(Local::load(&path)?.avatar_scale, 140.0);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        write_json_atomic(&path, &local)?;
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
