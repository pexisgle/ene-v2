#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod body;
mod computer;
mod desktop;
mod motions;
mod network;
mod onboarding;
mod overlay;
mod plugins;
#[cfg(target_os = "linux")]
mod screen_lock;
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
    /// Runs as a plugin's native extension process (started by the desktop).
    #[arg(long, hide = true)]
    native_extension: Option<PathBuf>,
    #[arg(long)]
    connect_only: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Local {
    id: String,
    eyes: bool,
    speaker: bool,
    stop_host_on_exit: bool,
    desktop_plugins: plugins::Preferences,
    #[serde(skip)]
    plugin_rows: Vec<plugins::Row>,
    workspace: Option<PathBuf>,
    #[serde(flatten)]
    avatar: network::AvatarSizes,
    vad: crate::sound::VadPreset,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            id: id(),
            eyes: false,
            speaker: true,
            stop_host_on_exit: true,
            desktop_plugins: plugins::Preferences::default(),
            plugin_rows: Vec::new(),
            workspace: None,
            avatar: network::AvatarSizes::default(),
            vad: crate::sound::VadPreset::default(),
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
    std::io::Write::write_all(&mut file, &serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl Args {
    /// The device id this launch registers with. A flag describes this process
    /// only and is never written back to the settings file.
    fn device_id(&self, local: &Local) -> String {
        self.client_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map_or_else(|| local.id.clone(), str::to_owned)
    }
}

/// This repository's development host folder, which `cargo` also points
/// `ENE_DEV_HOST_DIR` at.
///
/// It is built from the crate folder's ancestors rather than with `..`, which
/// the host's private folder check refuses.
fn repo_dev_host() -> PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .nth(2)
        .unwrap_or(manifest)
        .join("target")
        .join("run")
        .join("host")
}

/// The development host folder this launch uses, unless it keeps the user's
/// regular state.
///
/// An explicit `ENE_DEV_HOST_DIR` always wins. A debug build started straight
/// from `target/debug`, without cargo to set the variable, falls back to this
/// repository's `target/run/host`, so a development desktop never reads the
/// installed host's state.
fn dev_host_dir(explicit: Option<std::ffi::OsString>) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| cfg!(debug_assertions).then(repo_dev_host))
}

/// Where the desktop looks for its host, renderer and assets.
pub(crate) struct Paths {
    discovery: PathBuf,
    /// The development host folder this launch resolved, handed to the host it
    /// starts so both use the same state.
    dev_host: Option<PathBuf>,
    pub(crate) plugin_data: PathBuf,
    local_host: Option<PathBuf>,
    pub(crate) assets: PathBuf,
    model: Option<PathBuf>,
}

impl Paths {
    fn resolve(args: &Args, dirs: &ProjectDirs) -> Result<Self> {
        let using_default = args.connection.is_none();
        let dev_host = dev_host_dir(std::env::var_os("ENE_DEV_HOST_DIR"));
        let discovery = args
            .connection
            .clone()
            .or_else(|| {
                dev_host
                    .as_ref()
                    .map(|dir| dir.join("runtime/connection.json"))
            })
            .or_else(|| {
                // The local host's own runtime folder, where it publishes how to reach it.
                let host = ProjectDirs::from("", "", "ene-host")?;
                Some(
                    host.runtime_dir()
                        .map_or_else(|| host.cache_dir().join("runtime"), PathBuf::from)
                        .join("connection.json"),
                )
            })
            .context("cannot locate the host's runtime folder")?;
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
                // This repository's assets, so a debug build runs from any folder.
                PathBuf::from(if cfg!(debug_assertions) {
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets")
                } else {
                    "assets"
                }),
            ]
            .into_iter()
            .find(|path| path.join(motions::DIR).is_dir())
            .unwrap_or_else(|| PathBuf::from("assets"))
        });
        let model = args.model.clone().filter(|path| {
            let usable = path.is_file();
            if !usable {
                tracing::warn!(model = %path.display(), "avatar model override is not a file");
            }
            usable
        });
        let plugin_data = args
            .config_dir
            .clone()
            .unwrap_or_else(|| dirs.data_local_dir().to_owned());
        Ok(Self {
            discovery,
            dev_host,
            plugin_data,
            local_host,
            assets,
            model,
        })
    }
}

fn launch_renderer(
    runtime: &tokio::runtime::Runtime,
    (config, assets): (&Path, &Path),
    frame: &std::sync::Arc<overlay::core::frame::AvatarFrameState>,
    stop: &CancellationToken,
    desktop_events: &mpsc::Sender<ene_platform_os::tray::Action>,
    interactions: &tokio::sync::broadcast::Sender<overlay::renderer::AvatarTouch>,
) -> Option<(Renderer, std::sync::mpsc::Receiver<()>)> {
    let _runtime = runtime.enter();
    Renderer::launch(
        config.with_file_name("avatar-layout.json"),
        frame.clone(),
        assets.to_path_buf(),
        stop,
        desktop_events.clone(),
        interactions.clone(),
    )
    .inspect_err(|error| tracing::warn!(%error, "avatar overlay unavailable"))
    .ok()
}

/// Starts the output thread and the hint the recognizer sets.
///
/// The device lives on its own thread, so a reply never touches the render loop,
/// and the echo guard reads the same meter the lips do. Warming it here means
/// the first reply plays without opening a device first.
fn start_audio(
    frame: &std::sync::Arc<overlay::core::frame::AvatarFrameState>,
    speaker: bool,
    updates: &mpsc::Sender<network::Update>,
) -> sound::PlaybackHandle {
    let playback =
        sound::PlaybackHandle::spawn(std::sync::Arc::clone(frame), speaker, updates.clone());
    if speaker {
        playback.warm();
    }
    playback
}

/// Logs to stderr, at `info` unless `RUST_LOG` says otherwise.
fn init_tracing() {
    let _subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
}

/// The desktop settings file and what it holds.
fn load_local(args: &Args, dirs: &ProjectDirs) -> Result<(PathBuf, Local)> {
    let config = args
        .config_dir
        .as_deref()
        .unwrap_or_else(|| dirs.config_local_dir())
        .join("desktop-v2.json");
    std::fs::create_dir_all(config.parent().context("desktop config path missing")?)?;
    let local = Local::load(&config)?;
    Ok((config, local))
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    args.plugin.sort();
    args.plugin.dedup();
    init_tracing();
    if let Some(library) = &args.native_extension {
        return plugins::native::serve(library);
    }
    let dirs = ProjectDirs::from("", "", "ene").context("cannot locate user directories")?;
    let (config, mut local) = load_local(&args, &dirs)?;
    let paths = Paths::resolve(&args, &dirs)?;
    let stop = CancellationToken::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    let (desktop_events, tray_actions) = mpsc::channel(16);
    let (interactions, _) = tokio::sync::broadcast::channel(32);
    let frame = std::sync::Arc::new(overlay::core::frame::AvatarFrameState::default());
    #[cfg(target_os = "linux")]
    let screen_lock = screen_lock::spawn(&runtime, &frame, &stop);
    let (renderer, overlay_joined) = launch_renderer(
        &runtime,
        (&config, &paths.assets),
        &frame,
        &stop,
        &desktop_events,
        &interactions,
    )
    .unzip();
    let (updates, incoming) = mpsc::channel(96);
    let playback = start_audio(&frame, local.speaker, &updates);
    let (actions, requests) = mpsc::channel(64);
    let desktop = plugins::Desktop {
        renderer: renderer.clone(),
        touches: interactions.subscribe(),
        #[cfg(target_os = "linux")]
        lock: screen_lock.clone(),
        speech: actions.clone(),
    };
    let (plugin_catalog, selected, missing) = plugins::launch(
        &runtime,
        desktop,
        &paths,
        local.desktop_plugins.clone(),
        &args.plugin,
    )?;
    if missing || selected.unavailable {
        warn_unavailable_plugins(&updates);
    }
    // The window holds the same handle the plugin catalog hands its guards, so
    // it can report an approval card or the settings without a round trip.
    let awaiting = plugin_catalog.awaiting_user();
    local.plugin_rows = selected.rows;
    let workspace = workspace::Workspace::probe(local.workspace.as_deref());
    let (access, permissions) = tokio::sync::watch::channel(network::DeviceAccess::new(local.eyes));
    let device = device_identity(&args, &local, workspace.as_ref());
    let (voice_events, voice_audio) = mpsc::unbounded_channel();
    // The pinned Silero and Smart Turn models download themselves: the
    // microphone runs on the bundled earshot detector until they verify, and
    // the capture worker hot-swaps them in the moment they do.
    let models = sound::voice_model_wiring();
    let _sent = voice_events.send(sound::VoiceEvent::EngineStatus(
        sound::PREPARING_LABEL.to_owned(),
    ));
    spawn_voice_model_loader(&runtime, &config, models.clone(), voice_events.clone());
    let network = Network {
        discovery: paths.discovery,
        dev_host: paths.dev_host,
        connection_override: args.connection.is_some(),
        remote_config: network::remote_path(&config),
        local_host: paths.local_host.clone(),
        assets: paths.assets,
        device,
        access: permissions,
        renderer: renderer.clone(),
        plugins: selected.plugins.into(),
        plugin_catalog,
        stop: stop.clone(),
        speaker: local.speaker,
        avatar_sizes: local.avatar.clone(),
        avatar_model: paths.model,
        workspace: workspace.map(std::sync::Arc::new),
        voice: Some(voice_audio),
        playback: playback.clone(),
        perception: interactions,
        watch: network::WatchState::default(),
        #[cfg(target_os = "linux")]
        screen_lock,
    };
    let network_config = config.clone();
    let (network_finished, network_joined) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        network.run(requests, updates, network_config).await;
        let _signalled = network_finished.send(());
    });
    let tray = ene_platform_os::tray::start(runtime.handle(), desktop_events);
    desktop::open(desktop::DesktopInit {
        window: window::WindowInit {
            actions,
            access,
            updates: incoming,
            renderer,
            config,
            local,
            managed_host: paths.local_host.is_some(),
            events: voice_events,
            playback,
            models,
            awaiting,
        },
        tray_actions,
        open_settings: args.open_settings,
    });
    stop.cancel();
    shutdown(tray, overlay_joined.as_ref(), &network_joined, runtime);
    Ok(())
}

/// The identity and capabilities this device announces to the host.
fn device_identity(
    args: &Args,
    local: &Local,
    workspace: Option<&workspace::Workspace>,
) -> w::DeviceHello {
    let capabilities = workspace.map_or_else(Vec::new, workspace::Workspace::specs);
    w::DeviceHello {
        id: args.device_id(local),
        label: args.client_name.clone(),
        capabilities,
        ..Default::default()
    }
}

/// Warns the user in the UI when some desktop plugins failed to load.
fn warn_unavailable_plugins(updates: &mpsc::Sender<network::Update>) {
    let _sent = updates.try_send(network::Update::Notice(
        "一部の端末プラグインを読み込めません。設定を確認してください。".into(),
    ));
}

/// Spawns the background task that downloads, verifies and installs the
/// pinned voice models.
///
/// The capture worker polls the wiring's slot, so the task only fills it and
/// raises the ready flag; a failure reports the offline engine label instead.
fn spawn_voice_model_loader(
    runtime: &tokio::runtime::Runtime,
    config: &Path,
    models: sound::VoiceModelWiring,
    events: mpsc::UnboundedSender<sound::VoiceEvent>,
) {
    let models_dir = config.with_file_name("models");
    runtime.spawn(async move {
        let loaded = match sound::ensure_voice_models(models_dir).await {
            Ok(paths) => {
                match tokio::task::spawn_blocking(move || sound::load_voice_models(&paths)).await {
                    Ok(Ok(engines)) => Ok(engines),
                    Ok(Err(error)) => Err(error),
                    Err(join) => Err(anyhow::anyhow!("the voice model loader stopped: {join}")),
                }
            }
            Err(error) => Err(error),
        };
        match loaded {
            Ok(engines) => {
                *models.slot.lock() = Some(engines);
                models
                    .ready
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            Err(error) => {
                tracing::warn!(%error, "the voice models could not be loaded");
                let _closed = events.send(sound::VoiceEvent::EngineStatus(
                    sound::OFFLINE_LABEL.to_owned(),
                ));
            }
        }
    });
}

/// Stops every worker, waiting for the ones that own a thread or a stream.
fn shutdown(
    tray: ene_platform_os::tray::TrayHandle,
    overlay_joined: Option<&std::sync::mpsc::Receiver<()>>,
    network_joined: &std::sync::mpsc::Receiver<()>,
    runtime: tokio::runtime::Runtime,
) {
    // Joining the tray thread is what removes the icon from the shell.
    drop(tray);
    if let Some(joined) = overlay_joined {
        let _finished = joined.recv_timeout(std::time::Duration::from_secs(3));
    }
    let _finished = network_joined.recv_timeout(std::time::Duration::from_secs(6));
    runtime.shutdown_timeout(std::time::Duration::from_secs(3));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_development_host_dir_wins_and_a_debug_build_falls_back_to_the_repository() {
        let explicit = PathBuf::from("/tmp/ene-dev-host");
        assert_eq!(
            dev_host_dir(Some(explicit.clone().into_os_string())),
            Some(explicit)
        );
        assert_eq!(
            dev_host_dir(None),
            cfg!(debug_assertions).then(repo_dev_host)
        );
    }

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
    fn a_client_id_override_replaces_the_stored_id_for_one_launch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let stored = Local::load(&path)?.id;
        let override_args = Args::try_parse_from(["ene-client", "--client-id", "device-2"])?;
        assert_eq!(override_args.device_id(&Local::load(&path)?), "device-2");
        let blank = Args::try_parse_from(["ene-client", "--client-id", "  "])?;
        assert_eq!(blank.device_id(&Local::load(&path)?), stored);
        // The override never reached the file the settings window saves.
        assert_eq!(Local::load(&path)?.id, stored);
        Ok(())
    }

    #[test]
    fn an_old_settings_file_with_a_plugin_path_list_still_loads() -> Result<()> {
        let local = Local::parse(br#"{"id":"device-1","plugins":["/old/plugin"]}"#)?;
        assert_eq!(local.id, "device-1");
        let saved = serde_json::to_value(&local)?;
        assert!(saved.get("plugins").is_none());
        Ok(())
    }

    #[test]
    fn saving_the_settings_replaces_the_file_and_leaves_no_staging_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let mut local = Local::load(&path)?;
        local.avatar.set(Some("ene".into()), 140.0);
        local.save(&path)?;
        assert_eq!(Local::load(&path)?.avatar.of("ene"), 140.0);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        write_json_atomic(&path, &local)?;
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn the_settings_file_round_trips_the_vad_preset() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let mut local = Local::load(&path)?;
        local.vad = crate::sound::VadPreset {
            sensitivity: crate::sound::VadSensitivity::High,
            pause: crate::sound::VadPause::Long,
            aec_enabled: false,
        };
        local.save(&path)?;
        assert_eq!(Local::load(&path)?.vad, local.vad);
        let saved = serde_json::to_value(&local)?;
        assert_eq!(saved["vad"]["sensitivity"], "high");
        assert_eq!(saved["vad"]["pause"], "long");
        assert_eq!(saved["vad"]["aec_enabled"], false);
        let sensitivity = serde_json::from_value::<crate::sound::VadSensitivity>("normal".into())?;
        assert_eq!(sensitivity, crate::sound::VadSensitivity::Normal);
        Ok(())
    }

    #[test]
    fn a_settings_file_without_a_vad_preset_still_loads() -> Result<()> {
        let local = Local::parse(br#"{"id":"device-1","avatar_scale":120.0}"#)?;
        assert_eq!(local.vad, crate::sound::VadPreset::default());
        assert!((local.avatar.of("ene") - 120.0).abs() < f32::EPSILON);
        let partial = Local::parse(br#"{"vad":{"sensitivity":"low"}}"#)?;
        assert_eq!(
            partial.vad,
            crate::sound::VadPreset {
                sensitivity: crate::sound::VadSensitivity::Low,
                ..crate::sound::VadPreset::default()
            }
        );
        Ok(())
    }

    #[test]
    fn a_vad_preset_written_before_the_new_fields_loads_with_their_defaults() -> Result<()> {
        // A settings file from before AEC3 existed, with a field since removed.
        let older =
            Local::parse(br#"{"vad":{"sensitivity":"high","pause":"long","speculative":false}}"#)?;
        assert_eq!(older.vad.pause, crate::sound::VadPause::Long);
        assert!(older.vad.aec_enabled, "the canceller defaults back on");
        Ok(())
    }
}
