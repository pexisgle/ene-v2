use super::*;

#[derive(Deserialize)]
struct Discovery {
    endpoint: String,
    token: String,
}

#[derive(Clone)]
pub(super) struct Clients {
    pub(super) state: w::HostServiceClient<HttpClient>,
    pub(super) chat: w::ChatServiceClient<HttpClient>,
    pub(super) work: w::WorkServiceClient<HttpClient>,
    pub(super) settings: w::SettingsServiceClient<HttpClient>,
    pub(super) device: w::ClientServiceClient<HttpClient>,
    pub(super) voice: w::VoiceServiceClient<HttpClient>,
}

impl Clients {
    pub(super) async fn register_device(
        &self,
        device: w::Device,
    ) -> Result<w::Device, connectrpc::ConnectError> {
        Ok(self
            .device
            .register_device(w::DeviceChange {
                mutation: mutation(0),
                device: Some(device).into(),
                ..Default::default()
            })
            .await?
            .into_owned())
    }

    pub(super) fn connect(file: &Path, remote: &Path) -> Result<(Self, bool)> {
        // An explicitly configured remote host wins over the local discovery
        // file the managed host publishes.
        let chosen = if remote.is_file() { remote } else { file };
        let handle = std::fs::File::open(chosen)?;
        private_fs::verify(&handle)?;
        let Discovery { endpoint, token } = serde_json::from_reader(handle)?;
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
            voice: w::VoiceServiceClient::new(transport, config),
        }
    }
}

#[derive(Default)]
pub(super) struct LocalHost {
    child: Option<std::process::Child>,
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
        let mut command = std::process::Command::new(executable);
        command
            .env_remove("ENE_HOST_EXIT_ON_STDIN_EOF")
            .env("ENE_HOST_LOCAL_DEVICE_ID", device)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        if let Some(runtime) = discovery.parent() {
            command.env("ENE_HOST_RUNTIME_DIR", runtime);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Interrupting the desktop's terminal must not stop background work.
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        match command.spawn() {
            Ok(process) => self.child = Some(process),
            Err(_) => tracing::warn!("local host could not be started"),
        }
    }
}

impl Drop for LocalHost {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The host remains available. If it exits while the UI is still open,
            // reap it off the UI thread.
            let _reaper = std::thread::Builder::new()
                .name("ene-host-reaper".into())
                .spawn(move || {
                    let _status = child.wait();
                });
        }
    }
}
