#![forbid(unsafe_code)]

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

use crate::auth::HostGuard;
use crate::blobs::BlobStore;
use crate::state::{HostFolders, HostState};
use ene_domain::character::{BundledCharacter, MANIFEST};
use ene_domain::id::ClientId;
use ene_domain::types::ClientRole;
use ene_host_kernel::Kernel;
use ene_host_kernel::plugins::PluginRegistry;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_approval::ApprovalPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_memory::MemoryPlugin;
use ene_plugin_perception::PerceptionPlugin;
use ene_plugin_providers::CloudProvidersPlugin;
use ene_store::CoreStore;
use ene_store::credentials::SecretStore;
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
#[derive(Clone)]
pub struct HostConfig {
    /// Where to listen; `127.0.0.1:0` asks the OS for a free port.
    pub bind: SocketAddr,
    /// The state folder: `ene.sqlite`, avatars and plugin data.
    pub state_dir: PathBuf,
    /// The private runtime folder: `connection.json` and parked tokens.
    pub runtime_dir: PathBuf,
    /// Where API keys live.
    pub secrets: SecretStore,
    /// Where `assets/characters/*/character.toml` lives, when it was found.
    pub assets_dir: Option<PathBuf>,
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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostConfig")
            .field("bind", &self.bind)
            .field("state_dir", &self.state_dir)
            .field("runtime_dir", &self.runtime_dir)
            .field("assets_dir", &self.assets_dir)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_origins", &self.allowed_origins)
            .field("extra_plugins", &self.extra_plugins.len())
            .field("disconnect_grace", &self.disconnect_grace)
            .finish()
    }
}

impl HostConfig {
    /// A host over `state_dir`, listening on a free loopback port with an
    /// in-memory secret store: what an embedded host and a test want.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        let runtime_dir = state_dir.join("runtime");
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            state_dir,
            runtime_dir,
            secrets: SecretStore::memory(),
            assets_dir: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            extra_plugins: Vec::new(),
            disconnect_grace: std::time::Duration::ZERO,
        }
    }

    /// Sets the disconnect grace period before vacating a client's companions.
    pub fn with_disconnect_grace(mut self, grace: std::time::Duration) -> Self {
        self.disconnect_grace = grace;
        self
    }

    /// The same host with a different secret store.
    pub fn with_secrets(mut self, secrets: SecretStore) -> Self {
        self.secrets = secrets;
        self
    }

    /// The same host reading its characters from `assets_dir`.
    pub fn with_assets(mut self, assets_dir: impl Into<PathBuf>) -> Self {
        self.assets_dir = Some(assets_dir.into());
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
        // Leave `runtime_dir` itself for `PrivateDir::ensure` to create with
        // an owner-only ACL (pre-creating it with `create_dir_all` inherits
        // broader parent ACLs on Windows and makes `private-fs` refuse it).
        create_folders(&[&config.state_dir])?;
        if let Some(parent) = config.runtime_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            create_folders(&[parent])?;
        }
        let store = CoreStore::open(&config.state_dir).await?;
        // One persistent blob store serves both sides: the HTTP routes that
        // accept an upload, and the kernel's plugins, which read the bytes by id.
        let blobs = Arc::new(BlobStore::open(&config.state_dir)?);
        let kernel = open_kernel(&store, &config, blobs.clone()).await?;
        kernel.refresh_all_blobs().await;
        let listener = tokio::net::TcpListener::bind(config.bind).await?;
        let addr = listener.local_addr()?;
        let base_url = Url::parse(&format!("http://{addr}/"))?;
        let guard = HostGuard::new(config.allowed_hosts.clone(), config.allowed_origins.clone());
        let shutdown = CancellationToken::new();
        let state = Arc::new(
            HostState::new(
                kernel.clone(),
                store.clone(),
                HostFolders {
                    state: &config.state_dir,
                    runtime: &config.runtime_dir,
                },
                guard,
                blobs,
                shutdown.clone(),
            )
            .with_disconnect_grace(config.disconnect_grace),
        );
        let issued = state
            .auth
            .issue_local_client(
                &ClientId::from(LOCAL_CLIENT_ID),
                LOCAL_CLIENT_LABEL,
                base_url.as_str(),
                &config.runtime_dir,
            )
            .await?;
        tracing::info!(
            %addr,
            client = %issued.client_id,
            roles = ?issued.roles,
            "ene-host is listening"
        );
        let join_handle = serve_listener(
            listener,
            crate::http::router(state),
            kernel.clone(),
            &shutdown,
        );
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
/// The kernel is given the host's own `BlobStore`, so a plugin that needs an
/// image's bytes asks for them by id instead of being handed every byte of
/// every message.
async fn open_kernel(
    store: &CoreStore,
    config: &HostConfig,
    blobs: Arc<BlobStore>,
) -> anyhow::Result<Kernel> {
    let registry = Arc::new(PluginRegistry::load(store.clone(), config.secrets.clone()).await?);
    let kernel =
        Kernel::with_blob_reader(store.clone(), config.secrets.clone(), registry, blobs).await?;
    for plugin in built_in_plugins() {
        kernel.register_plugin(plugin, true).await?;
    }
    for plugin in &config.extra_plugins {
        kernel.register_plugin(plugin.clone(), false).await?;
    }
    seed_characters(&kernel, config.assets_dir.as_deref()).await?;
    Ok(kernel)
}

/// The plugins this host bundles: providers, memory, approval, perception and
/// the host tools.
///
/// Each is registered as bundled, so the tools it pins to the dialogue head
/// start approved, and each stays independently toggleable through
/// `PUT /v1/plugins/{id}` ([plugins](docs/design/plugins.md) 2).
fn built_in_plugins() -> Vec<Arc<dyn HostPlugin>> {
    vec![
        Arc::new(CloudProvidersPlugin::new()),
        Arc::new(MemoryPlugin::new()),
        Arc::new(ApprovalPlugin::new()),
        Arc::new(PerceptionPlugin::new()),
        Arc::new(HostToolsPlugin::new()),
    ]
}

/// Creates the companion of every bundled character the store does not have.
async fn seed_characters(kernel: &Kernel, assets_dir: Option<&Path>) -> anyhow::Result<()> {
    let Some(assets_dir) = assets_dir else {
        return Ok(());
    };
    let characters = bundled_characters(assets_dir);
    if characters.is_empty() {
        tracing::info!(path = %assets_dir.display(), "no bundled character was found");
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

/// Creates the folders a host keeps its state in.
fn create_folders(folders: &[&Path]) -> anyhow::Result<()> {
    for folder in folders {
        std::fs::create_dir_all(folder).map_err(|error| {
            anyhow::Error::new(error).context(format!("creating {}", folder.display()))
        })?;
    }
    Ok(())
}

/// Every `<assets_dir>/characters/<folder>/character.toml` that parses.
///
/// A broken definition is reported and skipped: one bad file must not stop the
/// host from serving the companions that do parse.
pub fn bundled_characters(assets_dir: &Path) -> Vec<BundledCharacter> {
    let characters_dir = assets_dir.join("characters");
    let Ok(entries) = std::fs::read_dir(&characters_dir) else {
        return Vec::new();
    };
    let mut characters = Vec::new();
    for entry in entries.flatten() {
        let manifest = entry.path().join(MANIFEST);
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        match BundledCharacter::parse(&text) {
            Ok(character) => characters.push(character),
            Err(error) => {
                tracing::warn!(path = %manifest.display(), %error, "a bundled character was skipped")
            }
        }
    }
    characters
}

/// The roles the local desktop token grants: it is both a presence and a node.
pub fn local_roles() -> [ClientRole; 2] {
    [ClientRole::Presence, ClientRole::Node]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_points_its_runtime_folder_inside_the_state_folder() {
        let config = HostConfig::new("/tmp/ene-host-test");
        assert_eq!(config.runtime_dir, config.state_dir.join("runtime"));
        assert_eq!(config.bind.port(), 0);
        assert_eq!(local_roles().len(), 2);
    }

    #[test]
    fn a_missing_assets_folder_yields_no_characters() {
        let temp = tempfile::tempdir().expect("temp dir");
        assert_eq!(bundled_characters(temp.path()).len(), 0);
    }

    #[test]
    fn the_shipped_character_is_read() {
        let repo_assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
        let characters = bundled_characters(&repo_assets);
        assert!(
            characters
                .iter()
                .any(|character| character.id.as_str() == "ene"),
            "the default character is part of the repository"
        );
    }
}
