use super::*;
use tokio::io::AsyncWriteExt as _;

const REMOTE_FILE: &str = "remote.json";

pub(crate) fn remote_path(config: &Path) -> PathBuf {
    config.with_file_name("private").join(REMOTE_FILE)
}

fn open_verified(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::open(path)?;
    private_fs::verify(&file)?;
    Ok(file)
}

/// Shows the configured endpoint even when the credential file needs repair.
pub(crate) fn remote_endpoint(config: &Path) -> Option<String> {
    let value: Value = serde_json::from_reader(open_verified(&remote_path(config)).ok()?).ok()?;
    value.get("endpoint")?.as_str().map(str::to_owned)
}

#[derive(Clone)]
pub(super) struct Clients {
    pub(super) state: w::HostServiceClient<HttpClient>,
    pub(super) chat: w::ChatServiceClient<HttpClient>,
    pub(super) work: w::WorkServiceClient<HttpClient>,
    pub(super) settings: w::SettingsServiceClient<HttpClient>,
    pub(super) device: w::ClientServiceClient<HttpClient>,
    pub(super) voice: w::VoiceServiceClient<HttpClient>,
    pub(super) local: w::LocalRuntimeServiceClient<HttpClient>,
}

impl Clients {
    pub(super) async fn register_device(
        &self,
        device: w::Device,
    ) -> Result<w::Device, connectrpc::ConnectError> {
        Ok(self
            .device
            .register_device(w::DeviceChange {
                device: Some(device).into(),
                ..Default::default()
            })
            .await?
            .into_owned())
    }

    pub(super) fn connect(
        file: &Path,
        remote: &Path,
        connection_override: bool,
    ) -> Result<(Self, bool)> {
        let chosen = if !connection_override && remote.is_file() {
            remote
        } else {
            file
        };
        let HostTarget { endpoint, token } = serde_json::from_reader(open_verified(chosen)?)?;
        let local = endpoint.starts_with("http://");
        let (transport, config) = if local {
            w::connect(&endpoint, &token)?
        } else {
            w::connect_remote(&endpoint, &token)?
        };
        Ok((Self::new(transport, config), local))
    }

    fn new(transport: HttpClient, config: ClientConfig) -> Self {
        Self {
            state: w::HostServiceClient::new(
                transport.clone(),
                config
                    .clone()
                    .with_default_max_message_size(48 * 1024 * 1024),
            ),
            chat: w::ChatServiceClient::new(transport.clone(), config.clone()),
            work: w::WorkServiceClient::new(transport.clone(), config.clone()),
            settings: w::SettingsServiceClient::new(transport.clone(), config.clone()),
            device: w::ClientServiceClient::new(transport.clone(), config.clone()),
            voice: w::VoiceServiceClient::new(transport.clone(), config.clone()),
            local: w::LocalRuntimeServiceClient::new(transport, config),
        }
    }
}

#[derive(Default)]
pub(super) struct LocalHost {
    child: Option<tokio::process::Child>,
    attempted: Option<std::time::Instant>,
}

impl LocalHost {
    pub(super) fn ensure_running(&mut self, executable: &Path, discovery: &Path, device: &str) {
        if self
            .child
            .as_mut()
            .is_some_and(|process| matches!(process.try_wait(), Ok(None)))
            || self
                .attempted
                .is_some_and(|start| start.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        self.attempted = Some(std::time::Instant::now());
        let mut command = tokio::process::Command::new(executable);
        command
            .arg("--desktop-parent")
            .env_remove("ENE_HOST_EXIT_ON_STDIN_EOF")
            .env("ENE_HOST_LOCAL_DEVICE_ID", device)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());
        if let Some(runtime) = discovery.parent() {
            command.env("ENE_HOST_RUNTIME_DIR", runtime);
        }
        #[cfg(unix)]
        {
            // Use the pipe for shutdown even when the desktop receives a terminal signal.
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        match command.spawn() {
            Ok(process) => self.child = Some(process),
            Err(_) => tracing::warn!("local host could not be started"),
        }
    }

    pub(super) async fn shutdown(self, config: &Path) {
        let Some(mut child) = self.child else { return };
        // Use the last saved preference, including changes made after the host started.
        if crate::Local::load(config).is_ok_and(|local| !local.stop_host_on_exit)
            && detach(&mut child).await.is_ok()
        {
            return;
        }
        // Waiting closes the child's stdin, which requests graceful shutdown.
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_ok_and(|status| status.is_ok())
        {
            return;
        }
        tracing::warn!("local host did not shut down cleanly, stopping it");
        if let Err(error) = child.kill().await {
            tracing::warn!(%error, "local host could not be stopped");
        }
    }
}

async fn detach(child: &mut tokio::process::Child) -> std::io::Result<()> {
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(b"detach\n").await?;
        stdin.flush().await?;
    }
    Ok(())
}

/// Writes or removes the protected remote host target in the desktop configuration directory.
///
/// The token never leaves the private config file, and the endpoint is validated
/// with the same https-only rules the client enforces at connect time.
pub(super) async fn save_remote_host(
    path: &Path,
    target: Option<HostTarget>,
) -> Result<Option<String>> {
    let runtime = path
        .parent()
        .context("remote configuration has no parent directory")?
        .to_owned();
    tokio::task::spawn_blocking(move || {
        use private_fs::{Durability, PrivateDir};
        let file = runtime.join(REMOTE_FILE);
        let Some(mut target) = target else {
            if file.exists() {
                PrivateDir::ensure(&runtime)?.remove_file(REMOTE_FILE, Durability::None)?;
            }
            return Ok(None);
        };
        target.endpoint = target.endpoint.trim().to_owned();
        target.token = target.token.trim().to_owned();
        ene_rpc::validate_remote_endpoint(&target.endpoint)
            .map_err(|error| anyhow::anyhow!("remote endpoint rejected: {error}"))?;
        ensure!(!target.token.is_empty(), "remote host token required");
        if let Some(parent) = runtime.parent() {
            std::fs::create_dir_all(parent)?;
        }
        PrivateDir::ensure(&runtime)?
            .write_atomic_durable(REMOTE_FILE, &serde_json::to_vec(&target)?)?;
        Ok(Some(target.endpoint))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn explicit_connection_wins_for_one_launch_without_rewriting_saved_remote() -> Result<()>
    {
        use clap::Parser as _;
        use private_fs::PrivateDir;

        let root = tempfile::tempdir()?;
        let explicit_dir = root.path().join("explicit");
        PrivateDir::ensure(&explicit_dir)?.write_atomic_durable(
            "connection.json",
            &serde_json::to_vec(&HostTarget {
                endpoint: "http://127.0.0.1:1234/rpc".into(),
                token: "explicit-fixture".into(),
            })?,
        )?;
        let explicit = explicit_dir.join("connection.json");
        let args = crate::Args::try_parse_from([
            std::ffi::OsStr::new("ene-client"),
            std::ffi::OsStr::new("--connection"),
            explicit.as_os_str(),
        ])?;
        let dirs = directories::ProjectDirs::from("", "", "ene").context("project directories")?;
        let paths = crate::Paths::resolve(&args, &dirs)?;
        let remote = remote_path(&root.path().join("desktop-v2.json"));
        save_remote_host(
            &remote,
            Some(HostTarget {
                endpoint: "https://ene.example.com/rpc".into(),
                token: "saved-fixture".into(),
            }),
        )
        .await?;
        let before = std::fs::read(&remote)?;

        let (_, local) = Clients::connect(&paths.discovery, &remote, args.connection.is_some())?;
        assert!(local);
        let (_, local) = Clients::connect(&paths.discovery, &remote, false)?;
        assert!(!local);
        assert_eq!(std::fs::read(&remote)?, before);
        Ok(())
    }

    #[tokio::test]
    async fn remote_credentials_are_written_to_the_same_private_path_used_on_launch() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let config = root.path().join("desktop-v2.json");
        let path = remote_path(&config);
        let target = HostTarget {
            endpoint: "https://ene.example.com/rpc".into(),
            token: "fixture-token".into(),
        };
        assert_eq!(
            save_remote_host(&path, Some(target)).await?.as_deref(),
            Some("https://ene.example.com/rpc")
        );
        let saved: HostTarget = serde_json::from_reader(open_verified(&path)?)?;
        assert_eq!(saved.token, "fixture-token");
        assert_eq!(remote_endpoint(&config), Some(saved.endpoint));
        save_remote_host(&path, None).await?;
        assert!(!path.exists());
        Ok(())
    }
}
