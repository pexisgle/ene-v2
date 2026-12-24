//! The desktop client: how it is started, the preferences it keeps on this machine,
//! and the parts it starts.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod body;
mod desktop;
mod floating;
mod host;
mod motions;
mod network;
mod overlay;
mod plugins;
mod pod;
mod preferences;
mod screen;
mod settings;
mod sound;
mod state;
mod ui;
mod workspace;

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use ene_rpc as w;
use motions::Catalog;
use network::Network;
use overlay::{Audience, Avatars, Overlay};
use plugins::Plugins;
use preferences::PreferenceFile;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "ene desktop companion")]
struct Args {
    #[arg(long, env = "ENE_HOST_CONNECTION")]
    connection: Option<PathBuf>,
    /// Store desktop preferences in this directory.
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
    connect_only: bool,
}

impl Args {
    /// The device id this launch registers with. A flag describes this process
    /// only and is never written back to the settings file.
    fn device_id(&self, preferences: &PreferenceFile) -> String {
        let own = self.client_id.as_deref().map(str::trim);
        let own = own.filter(|id| !id.is_empty());
        own.map_or_else(|| preferences.get().id.clone(), str::to_owned)
    }
}

/// This repository, which a debug build runs from in whatever folder it starts.
fn repository() -> Option<&'static Path> {
    let mut above = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors();
    above.nth(2).filter(|_| cfg!(debug_assertions))
}

/// The development host folder this launch uses, unless it keeps the user's
/// regular state.
///
/// An explicit `ENE_DEV_HOST_DIR` always wins. A debug build started without
/// cargo, which sets the variable, falls back to the same folder, so a
/// development desktop never reads the installed host's state.
fn dev_host_dir(explicit: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let own = || Some(repository()?.join("target/run/host"));
    explicit.map(PathBuf::from).or_else(own)
}

/// Where the desktop looks for its host and assets.
pub(crate) struct Paths {
    home: network::Home,
    pub(crate) plugin_data: PathBuf,
    assets: PathBuf,
    /// The avatar that replaces every companion's own.
    model: Option<PathBuf>,
}

impl Paths {
    fn resolve(args: &Args, dirs: &ProjectDirs, remote: network::Remote) -> Result<Self> {
        let pinned = args.connection.is_some();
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
        let executable = args
            .local_host
            .clone()
            .or_else(|| (!pinned && !args.connect_only && host_exe.is_file()).then_some(host_exe));
        let assets = args.assets.clone().unwrap_or_else(|| {
            let installed = ["assets", "../share/ene/assets"].map(|path| sibling.join(path));
            let shared = [
                "/usr/local/share/ene/assets",
                "/usr/share/ene/assets",
                "assets",
            ];
            let own = repository().map(|repository| repository.join("assets"));
            let places = installed.into_iter().chain(shared.map(PathBuf::from));
            let mut places = places.chain(own);
            let found = places.find(|path| path.join(motions::DIR).is_dir());
            found.unwrap_or_else(|| "assets".into())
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
            home: network::Home {
                discovery,
                pinned,
                remote,
                executable,
                dev_host,
                process: None,
            },
            plugin_data,
            assets,
            model,
        })
    }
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

/// The file this desktop keeps its preferences in, and others beside it.
fn preferences(args: &Args, dirs: &ProjectDirs) -> Result<PreferenceFile> {
    let folder = args.config_dir.as_deref();
    let folder = folder.unwrap_or_else(|| dirs.config_local_dir());
    std::fs::create_dir_all(folder)?;
    PreferenceFile::open(&folder.join("desktop-v2.json"))
}

fn main() -> Result<()> {
    let mut args = Args::parse();
    args.plugin.sort();
    args.plugin.dedup();
    init_tracing();
    let dirs = ProjectDirs::from("", "", "ene").context("cannot locate user directories")?;
    let preferences = preferences(&args, &dirs)?;
    let remote = network::Remote::open(preferences.beside("remote"));
    let paths = Paths::resolve(&args, &dirs, remote.clone())?;
    let device = args.device_id(&preferences);
    let stop = CancellationToken::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    let _runtime = runtime.enter();
    let (desktop_actions, asked) = mpsc::unbounded_channel();
    let (touches, _) = broadcast::channel(32);
    let motions = Arc::new(Catalog::load(&paths.assets));
    let screen = screen::watched(&stop);
    let audience = Audience {
        actions: desktop_actions.clone(),
        touches: touches.clone(),
    };
    let (voice_events, voice) = mpsc::unbounded_channel();
    let (heard, status) = watch::channel(sound::VoiceStatus::default());
    let ears = sound::Ears::listen(preferences.watch(), voice_events, status)?;
    tokio::spawn(sound::prepare_judge(
        preferences.beside("models"),
        ears.clone(),
    ));
    let speaker = sound::Speaker::new(ears.clone());
    let (overlay, overlay_joined) = Overlay::launch(
        motions.clone(),
        speaker.clone(),
        screen.clone(),
        audience,
        stop.clone(),
    )?;
    let (updates, incoming) = mpsc::channel(96);
    let link = watch::Sender::default();
    // The window says when it waits for the person, and the plugins' guards read it.
    let awaiting = plugins::Awaited::default();
    let desktop = plugins::Desktop {
        overlay: overlay.clone(),
        motions: motions.clone(),
        touches: touches.subscribe(),
        screen: screen.clone(),
        awaiting: awaiting.clone(),
        link: link.subscribe(),
        preferences: preferences.clone(),
        updates: updates.clone(),
    };
    let plugins = Plugins::launch(desktop, &paths, args.plugin)?;
    let avatars = Avatars::launch(
        overlay.clone(),
        paths.model,
        dirs.cache_dir().join("avatars"),
        link.subscribe(),
        preferences.watch(),
    );
    let managed = paths.home.executable.is_some();
    let network = Network {
        home: paths.home,
        device: w::DeviceHello {
            id: device.clone(),
            label: args.client_name,
            ..Default::default()
        },
        tools: network::Tools::new(
            &preferences.get(),
            overlay.clone(),
            motions,
            plugins.running.clone(),
        ),
        avatars,
        preferences: preferences.clone(),
        speaker: speaker.clone(),
        touches,
        screen,
        activations: watch::Sender::default(),
        operations: network::Operations::default(),
        link,
        updates,
        retry: network::FIRST_RETRY,
    };
    let (network_finished, network_joined) = std::sync::mpsc::channel();
    let stopped = stop.clone();
    tokio::spawn(async move {
        network.run(voice, heard, stopped).await;
        let _signalled = network_finished.send(());
    });
    let tray = ene_platform_os::tray::start(&desktop::TRAY, desktop_actions);
    let start = desktop::Start {
        device,
        awaiting,
        updates: incoming,
        actions: asked,
        open_settings: args.open_settings,
    };
    desktop::open(start, move |host| desktop::Desk {
        host,
        ears,
        preferences,
        plugins,
        speaker,
        overlay,
        remote,
        managed,
        settings: None,
    });
    stop.cancel();
    shutdown(tray, &overlay_joined, &network_joined, runtime);
    Ok(())
}

/// Stops every worker, waiting for the ones that own a thread or a stream.
fn shutdown(
    tray: ene_platform_os::tray::Tray,
    overlay_joined: &std::sync::mpsc::Receiver<()>,
    network_joined: &std::sync::mpsc::Receiver<()>,
    runtime: tokio::runtime::Runtime,
) {
    // Joining the tray thread is what removes the icon from the shell.
    drop(tray);
    let _finished = overlay_joined.recv_timeout(std::time::Duration::from_secs(3));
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
            dev_host_dir(None).is_some_and(|dir| dir.ends_with("target/run/host")),
            cfg!(debug_assertions)
        );
    }

    #[test]
    fn a_client_id_override_replaces_the_stored_id_for_one_launch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("desktop-v2.json");
        let kept = PreferenceFile::open(&path)?;
        let named = Args::try_parse_from(["ene-client", "--client-id", "device-2"])?;
        assert_eq!(named.device_id(&kept), "device-2");
        let blank = Args::try_parse_from(["ene-client", "--client-id", "  "])?;
        assert_eq!(blank.device_id(&kept), kept.get().id);
        // The file still holds the generated one.
        assert_eq!(PreferenceFile::open(&path)?.get().id, kept.get().id);
        Ok(())
    }
}
