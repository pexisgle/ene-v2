//! Starting and stopping a whole host: the store, the kernel, the built-in
//! plugins, the bundled characters and the listener.
//!
//! [`HostServer::start`] is the one entry point the binary and the integration
//! tests share. It wires the five built-in Host plugins automatically — the
//! cloud providers, memory, approval, perception and the host tools — each of
//! which the person can turn off or replace on its own; a sidecar or an external
//! plugin can be added through `extra_plugins`. It gives this device an
//! owner-only token and returns a [`RunningHost`] whose `base_url` and
//! `local_token` a client can talk to at once.
//!
//! The transport surface lives in the submodules beside this file:
//! [`auth`] holds the device tokens, the one-time pairing invites and the
//! `Host` / `Origin` / CORS guard, [`blobs`] the short-lived blob store and
//! the content-addressed avatars, [`http`] serves every `/v1/*` route,
//! [`ws`] the WebSocket endpoints, [`state`] what the transport remembers
//! besides the kernel, and [`error`] the one typed refusal both transports
//! share.

pub mod auth;
pub mod blobs;
pub mod error;
pub mod http;
pub mod state;
pub mod ws;

use self::blobs::BlobStore;
use self::state::HostState;
use crate::paths::{AssetsDir, HostDirs};
use ene_domain::character::{BundledCharacter, MANIFEST};
use ene_domain::id::ClientId;
use ene_host_kernel::Kernel;
use ene_host_kernel::plugins::PluginRegistry;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_approval::ApprovalPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_memory::MemoryPlugin;
use ene_plugin_perception::PerceptionPlugin;
use ene_plugin_providers::CloudProvidersPlugin;
use ene_store::credentials::SecretStore;
use ene_store::{CoreStore, SettingsStore};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

/// The client id the desktop host issues itself on first boot.
pub const LOCAL_CLIENT_ID: &str = "local-desktop";
/// The display name that token pairs with.
pub const LOCAL_CLIENT_LABEL: &str = "This device";

/// How long the kernel may take to stop once the listener has ended.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Everything one host needs before it is listening.
///
/// Programmatic construction ([`HostConfig::new`] and the `with_*` builders)
/// controls the transport/bootstrap settings (`bind`, `dirs`, `secrets`,
/// `assets`, `allowed_hosts`, `allowed_origins`) directly: neither
/// `config.json`'s `"server"` section nor `ENE_*` env vars are applied to
/// them. Only [`crate::config::load_from_cli`] layers those sources in, and
/// [`crate::config::load_for_embedded`] reads just the settings sections
/// (`host`, `connections`, `model_assignments`, `plugins`) from
/// `config.json`.
#[derive(Clone)]
pub struct HostConfig {
    /// Where to listen; `127.0.0.1:0` asks the OS for a free port.
    pub bind: SocketAddr,
    /// The state and private runtime folders.
    pub dirs: HostDirs,
    /// Where API keys live.
    pub secrets: SecretStore,
    /// Pre-loaded settings store (e.g. from `figment`); when `None`,
    /// [`HostServer::start`] loads `<dirs.config>` directly without env
    /// overlays via [`crate::config::load_for_embedded`], which reads only
    /// the settings sections and never `config.json`'s `"server"` section or
    /// `ENE_*` env vars.
    pub settings: Option<SettingsStore>,
    /// Optional read-only bundled assets folder.
    pub assets: Option<AssetsDir>,
    /// `Host` authorities trusted besides loopback.
    pub allowed_hosts: Vec<String>,
    /// Browser origins trusted besides loopback.
    pub allowed_origins: Vec<String>,
    /// Extra Host plugins to register beside the built-in providers.
    pub extra_plugins: Vec<Arc<dyn HostPlugin>>,
    /// How long a disconnected client's residency and node entry are held
    /// before being vacated (`docs/api.md` 3-3: 30s in production, 0 in tests).
    pub disconnect_grace: std::time::Duration,
}

impl std::fmt::Debug for HostConfig {
    /// The plugins only by count: a plugin is no `Debug` value, and this struct
    /// is what a test prints when a host will not start.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostConfig")
            .field("bind", &self.bind)
            .field("dirs", &self.dirs)
            .field("settings_loaded", &self.settings.is_some())
            .field("assets", &self.assets)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_origins", &self.allowed_origins)
            .field("extra_plugins", &self.extra_plugins.len())
            .field("disconnect_grace", &self.disconnect_grace)
            .finish()
    }
}

impl HostConfig {
    /// A host over `state_dir`, listening on a free loopback port with an
    /// in-memory secret store: what an embedded host and a test want. The
    /// transport/bootstrap settings are exactly what is constructed here —
    /// `config.json`'s `"server"` section and `ENE_*` env vars are not
    /// consulted.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            dirs: HostDirs::from_state(state_dir),
            secrets: SecretStore::memory(),
            settings: None,
            assets: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            extra_plugins: Vec::new(),
            disconnect_grace: std::time::Duration::ZERO,
        }
    }

    /// The same host with a different secret store.
    pub fn with_secrets(mut self, secrets: SecretStore) -> Self {
        self.secrets = secrets;
        self
    }

    /// The same host with a pre-loaded settings store.
    pub fn with_settings(mut self, settings: SettingsStore) -> Self {
        self.settings = Some(settings);
        self
    }

    /// The same host reading its characters from `assets_dir`.
    pub fn with_assets(mut self, assets_dir: impl Into<PathBuf>) -> Self {
        self.assets = Some(AssetsDir::new(assets_dir));
        self
    }

    /// The same host with extra Host plugins registered beside the built-in
    /// providers.
    pub fn with_plugins(mut self, plugins: Vec<Arc<dyn HostPlugin>>) -> Self {
        self.extra_plugins = plugins;
        self
    }

    /// The same host trusting these `Host` authorities and browser origins.
    pub fn with_guard(mut self, allowed_hosts: Vec<String>, allowed_origins: Vec<String>) -> Self {
        self.allowed_hosts = allowed_hosts;
        self.allowed_origins = allowed_origins;
        self
    }
}

/// A host that is listening and can be shut down.
pub struct RunningHost {
    /// The address it bound.
    pub addr: SocketAddr,
    /// The base URL a client joins `/v1/...` onto.
    pub base_url: Url,
    /// The owner-only token this device was issued.
    pub local_token: String,
    /// The device id that token is bound to.
    pub local_client_id: ClientId,
    /// The kernel behind the transport.
    pub kernel: Kernel,
    /// The core database behind the kernel.
    pub store: CoreStore,
    /// Cancelled to stop serving.
    pub shutdown: CancellationToken,
    /// The serving task.
    pub join_handle: JoinHandle<()>,
}

impl std::fmt::Debug for RunningHost {
    /// Never the token: it is the whole authority of this device.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningHost")
            .field("addr", &self.addr)
            .field("base_url", &self.base_url.as_str())
            .field("local_client_id", &self.local_client_id)
            .finish_non_exhaustive()
    }
}

impl RunningHost {
    /// Stops serving and waits for the listener to let go.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        // The handle is awaited in place: a host that also shuts down on drop
        // cannot have a field moved out of it.
        if let Err(error) = (&mut self.join_handle).await {
            tracing::warn!(%error, "the server task ended badly");
        }
    }
}

impl Drop for RunningHost {
    /// Dropping a host stops it: the listener ends, the kernel stops, and every
    /// background ticker a plugin started (such as `ene.host-tools`' schedule
    /// timer) is shut down with it instead of outliving the host it works for.
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// The host server: one call to start listening.
#[derive(Debug)]
pub struct HostServer;

impl HostServer {
    /// Opens the store, wires the kernel and plugins, and serves `/v1/*`.
    pub async fn start(config: HostConfig) -> anyhow::Result<RunningHost> {
        create_folder(&config.dirs.state)?;
        // `runtime` itself is left to `PrivateDir::ensure`, which creates it
        // with an owner-only ACL: pre-creating it with `create_dir_all` inherits
        // broader parent ACLs on Windows and makes `private-fs` refuse it.
        if let Some(parent) = config
            .dirs
            .runtime
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            create_folder(parent)?;
        }
        let store = CoreStore::open(&config.dirs.state).await?;
        let settings = match config.settings.clone() {
            Some(loaded) => loaded,
            None => crate::config::load_for_embedded(&config.dirs)?,
        };
        // Embedded and test hosts validate `host.timezone` at startup too, so
        // a bad name in `config.json` fails fast instead of inside a prompt.
        ene_host_kernel::settings::validate_startup(&settings)?;
        // One blob store serves both sides: the HTTP routes that accept an
        // upload, and the kernel's plugins, which read the bytes by id.
        let blobs = Arc::new(BlobStore::open(config.dirs.blobs_dir())?);
        let kernel = open_kernel(&store, &settings, &config, blobs.clone()).await?;
        kernel.refresh_all_blobs().await;
        let listener = tokio::net::TcpListener::bind(config.bind).await?;
        let addr = listener.local_addr()?;
        let base_url = Url::parse(&format!("http://{addr}/"))?;
        let shutdown = CancellationToken::new();
        let state = Arc::new(HostState::new(
            kernel.clone(),
            store.clone(),
            &config,
            blobs,
            shutdown.clone(),
        ));
        let issued = state
            .auth
            .issue_local_client(
                &ClientId::from(LOCAL_CLIENT_ID),
                LOCAL_CLIENT_LABEL,
                base_url.as_str(),
            )
            .await?;
        tracing::info!(
            %addr,
            client = %issued.client_id,
            roles = ?issued.roles,
            "ene-host is listening"
        );
        let join_handle = serve_listener(listener, http::router(state), kernel.clone(), &shutdown);
        Ok(RunningHost {
            addr,
            base_url,
            local_token: issued.token,
            local_client_id: issued.client_id,
            kernel,
            store,
            shutdown,
            join_handle,
        })
    }
}

/// Opens the kernel over the store and registers every plugin this host wires.
///
/// Each plugin is bundled, so the tools it pins to the dialogue head start
/// approved, and each stays independently toggleable through
/// `PUT /v1/plugins/{id}` ([plugins](docs/design/plugins.md) 2). The kernel is
/// given the host's own `BlobStore`, so a plugin that needs an image's bytes
/// asks for them by id instead of being handed every byte of every message.
async fn open_kernel(
    store: &CoreStore,
    settings: &SettingsStore,
    config: &HostConfig,
    blobs: Arc<BlobStore>,
) -> anyhow::Result<Kernel> {
    let registry = Arc::new(
        PluginRegistry::load(store.clone(), settings.clone(), config.secrets.clone()).await?,
    );
    let kernel = Kernel::new(
        store.clone(),
        settings.clone(),
        config.secrets.clone(),
        registry,
        Some(blobs),
    )
    .await?;
    let built_in: [Arc<dyn HostPlugin>; 5] = [
        Arc::new(CloudProvidersPlugin::new()),
        Arc::new(MemoryPlugin::new()),
        Arc::new(ApprovalPlugin::new()),
        Arc::new(PerceptionPlugin::new()),
        Arc::new(HostToolsPlugin::new()),
    ];
    for plugin in built_in {
        kernel.register_plugin(plugin, true).await?;
    }
    for plugin in &config.extra_plugins {
        kernel.register_plugin(plugin.clone(), false).await?;
    }
    if let Some(assets) = config.assets.as_ref() {
        seed_characters(&kernel, assets).await?;
    }
    Ok(kernel)
}

/// Creates the companion of every bundled character the store does not have.
async fn seed_characters(kernel: &Kernel, assets: &AssetsDir) -> anyhow::Result<()> {
    let characters_dir = assets.characters_dir();
    let characters = bundled_characters(&characters_dir);
    if characters.is_empty() {
        tracing::info!(path = %characters_dir.display(), "no bundled character was found");
    }
    for companion_id in kernel.bootstrap_bundled_characters(characters).await? {
        tracing::info!(companion = %companion_id, "a bundled companion was created");
    }
    Ok(())
}

/// Serves `router` on `listener` until `shutdown` is cancelled. The same token
/// is what closes every open WebSocket with `1012` (`docs/api.md` 3-1).
fn serve_listener(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    kernel: Kernel,
    shutdown: &CancellationToken,
) -> JoinHandle<()> {
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let served = axum::serve(listener, router)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await;
        if let Err(error) = served {
            tracing::warn!(%error, "the listener stopped");
        }
        // One limit covers the whole stop, so a plugin that hangs cannot keep
        // the process alive.
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, kernel.shutdown()).await {
            Ok(()) => {}
            Err(_) => tracing::warn!(
                seconds = SHUTDOWN_TIMEOUT.as_secs(),
                "the kernel did not stop in time"
            ),
        }
    })
}

/// Creates one folder a host keeps its state in.
fn create_folder(folder: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(folder).map_err(|error| {
        anyhow::Error::new(error).context(format!("creating {}", folder.display()))
    })
}

/// Every `<characters_dir>/<folder>/character.toml` that parses.
///
/// A broken definition is reported and skipped: one bad file must not stop the
/// host from serving the companions that do parse.
pub fn bundled_characters(characters_dir: &Path) -> Vec<BundledCharacter> {
    let Ok(entries) = std::fs::read_dir(characters_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let manifest = entry.path().join(MANIFEST);
            let text = std::fs::read_to_string(&manifest).ok()?;
            match BundledCharacter::parse(&text) {
                Ok(character) => Some(character),
                Err(error) => {
                    tracing::warn!(path = %manifest.display(), %error, "a bundled character was skipped");
                    None
                }
            }
        })
        .collect()
}
