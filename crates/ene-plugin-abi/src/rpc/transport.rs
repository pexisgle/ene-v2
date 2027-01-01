//! The dedicated IPC transports a plugin link can ride on: an in-memory
//! `tokio::io::duplex`, a Windows Named Pipe, or a Unix Domain Socket.
//!
//! All three carry the exact same [`crate::host`] contract, so a plugin that
//! starts as a built-in crate moves behind a real IPC boundary by swapping
//! [`connect_duplex`] for [`spawn_plugin_process`] and nothing else.

use super::PluginHandle;
use super::serve_plugin_io_with_abi;
use super::{ABI_VERSION, IPC_ENV_VAR};
use crate::host::HostPlugin;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use uuid::Uuid;

/// Buffer size for in-memory `tokio::io::duplex` plugin links.
const DUPLEX_BUFFER_BYTES: usize = 64 * 1024;

/// How long the host waits for a freshly spawned plugin binary to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum characters logged from a single line of plugin stdout/stderr.
const MAX_LOG_LINE_CHARS: usize = 512;

/// The wait between two attempts to open a Named Pipe the other side has not
/// finished creating.
#[cfg(windows)]
const PIPE_RETRY_DELAY: Duration = Duration::from_millis(50);

/// How many times the host retries opening a busy Named Pipe, which bounds the
/// wait at [`PIPE_RETRY_DELAY`] times this.
#[cfg(windows)]
const PIPE_OPEN_ATTEMPTS: u8 = 100;

/// `ERROR_PIPE_BUSY`: every Named Pipe instance is still serving a previous
/// connection, so the peer is there but not yet listening.
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

/// Connects a built-in plugin over an in-memory `tokio::io::duplex` stream,
/// using the exact same wire contract as an external process.
///
/// A test or a host that wants the IPC encoding without a process uses this; a
/// production built-in plugin uses [`PluginHandle::local`] instead, which skips
/// the encoding entirely.
pub async fn connect_duplex<P>(plugin: Arc<P>) -> anyhow::Result<PluginHandle>
where
    P: HostPlugin,
{
    connect_duplex_with_abi(plugin, ABI_VERSION).await
}

/// Same as [`connect_duplex`], letting the serving side declare another
/// `server_abi_version` so a test can prove a mismatch is rejected.
pub async fn connect_duplex_with_abi<P>(
    plugin: Arc<P>,
    server_abi_version: u32,
) -> anyhow::Result<PluginHandle>
where
    P: HostPlugin,
{
    let (host_io, plugin_io) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
    drop(tokio::spawn(async move {
        if let Err(error) = serve_plugin_io_with_abi(plugin, plugin_io, server_abi_version).await {
            tracing::debug!(%error, "in-memory plugin rpc server ended");
        }
    }));
    PluginHandle::connect_io(host_io).await
}

/// Spawns an external Rust plugin executable and connects to it over a dedicated
/// IPC channel, forwarding its `stdout` and `stderr` to `tracing` so log noise
/// never reaches the RPC stream.
pub async fn spawn_plugin_process<I, S>(exe: &Path, args: I) -> anyhow::Result<PluginHandle>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    #[cfg(windows)]
    {
        spawn_windows(exe, args).await
    }
    #[cfg(unix)]
    {
        spawn_unix(exe, args).await
    }
}

/// Entrypoint helper for an external Rust plugin binary: connects to the
/// dedicated IPC endpoint named in [`IPC_ENV_VAR`] and serves `plugin` until the
/// host disconnects.
pub async fn serve_from_env<P>(plugin: Arc<P>) -> anyhow::Result<()>
where
    P: HostPlugin,
{
    serve_from_env_with_abi(plugin, ABI_VERSION).await
}

/// Same as [`serve_from_env`], declaring `abi_version` instead of
/// [`ABI_VERSION`].
pub async fn serve_from_env_with_abi<P>(plugin: Arc<P>, abi_version: u32) -> anyhow::Result<()>
where
    P: HostPlugin,
{
    let endpoint = std::env::var(IPC_ENV_VAR)
        .map_err(|_| anyhow::anyhow!("{IPC_ENV_VAR} is not set in the plugin environment"))?;
    #[cfg(windows)]
    {
        let client = open_named_pipe(&endpoint).await?;
        serve_plugin_io_with_abi(plugin, client, abi_version).await
    }
    #[cfg(unix)]
    {
        let stream = tokio::net::UnixStream::connect(&endpoint).await?;
        serve_plugin_io_with_abi(plugin, stream, abi_version).await
    }
}

/// Opens a Named Pipe the host created, retrying while every instance is still
/// busy, as remoc's own named pipe transport does.
#[cfg(windows)]
async fn open_named_pipe(
    endpoint: &str,
) -> anyhow::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let mut attempts: u8 = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
            Ok(client) => return Ok(client),
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && attempts < PIPE_OPEN_ATTEMPTS =>
            {
                attempts = attempts.saturating_add(1);
                tokio::time::sleep(PIPE_RETRY_DELAY).await;
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "the plugin endpoint {endpoint} could not be opened: {error}"
                ));
            }
        }
    }
}

/// Owned child process and log-forwarding tasks, killed with the handle that
/// owns them.
#[derive(Debug)]
pub(crate) struct ProcessGuard {
    child: Child,
    stdout_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(unix)]
    socket_path: std::path::PathBuf,
}

impl ProcessGuard {
    fn new(mut child: Child, label: &str, #[cfg(unix)] socket_path: std::path::PathBuf) -> Self {
        let stdout_task = child
            .stdout
            .take()
            .map(|stdout| spawn_log_forwarder(stdout, label.to_owned(), false));
        let stderr_task = child
            .stderr
            .take()
            .map(|stderr| spawn_log_forwarder(stderr, label.to_owned(), true));
        Self {
            child,
            stdout_task,
            stderr_task,
            #[cfg(unix)]
            socket_path,
        }
    }

    /// Terminates the child process immediately and reaps it.
    pub(crate) async fn kill(&mut self) -> anyhow::Result<()> {
        self.child.kill().await?;
        drop(self.child.wait().await);
        self.abort_log_tasks();
        Ok(())
    }

    fn abort_log_tasks(&mut self) {
        if let Some(task) = self.stdout_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.abort_log_tasks();
        #[cfg(unix)]
        {
            drop(std::fs::remove_file(&self.socket_path));
        }
    }
}

fn spawn_log_forwarder<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    label: String,
    is_stderr: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed: String = line.chars().take(MAX_LOG_LINE_CHARS).collect();
            if is_stderr {
                tracing::warn!(plugin = %label, stream = "stderr", "{trimmed}");
            } else {
                tracing::debug!(plugin = %label, stream = "stdout", "{trimmed}");
            }
        }
    })
}

fn exe_label(exe: &Path) -> String {
    exe.file_name().map_or_else(
        || "plugin".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(windows)]
async fn spawn_windows<I, S>(exe: &Path, args: I) -> anyhow::Result<PluginHandle>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_name = format!(r"\\.\pipe\ene-plugin-{}", Uuid::new_v4());
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&pipe_name)?;

    let mut child = Command::new(exe)
        .args(args)
        .env(IPC_ENV_VAR, &pipe_name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    tokio::select! {
        result = tokio::time::timeout(CONNECT_TIMEOUT, server.connect()) => {
            result
                .map_err(|_| anyhow::anyhow!("plugin did not connect within {}s", CONNECT_TIMEOUT.as_secs()))??;
        }
        status = child.wait() => {
            let status = status?;
            anyhow::bail!("plugin exited before connecting: {status}");
        }
    }

    let guard = ProcessGuard::new(child, &exe_label(exe));
    match tokio::time::timeout(CONNECT_TIMEOUT, PluginHandle::connect_io(server)).await {
        Ok(Ok(plugin)) => Ok(plugin.with_process(guard)),
        Ok(Err(error)) => {
            drop(guard);
            Err(error)
        }
        Err(_) => {
            drop(guard);
            anyhow::bail!("plugin handshake timed out")
        }
    }
}

#[cfg(unix)]
async fn spawn_unix<I, S>(exe: &Path, args: I) -> anyhow::Result<PluginHandle>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let socket_path = std::env::temp_dir().join(format!("ene-plugin-{}.sock", Uuid::new_v4()));
    let listener = UnixListener::bind(&socket_path)?;
    // Only the person running `ene` reaches the socket: the plugin process is
    // ours, and nothing else on the machine needs the channel.
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

    let mut child = Command::new(exe)
        .args(args)
        .env(IPC_ENV_VAR, &socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let stream = tokio::select! {
        result = tokio::time::timeout(CONNECT_TIMEOUT, listener.accept()) => {
            match result {
                Ok(accepted) => accepted.map(|(stream, _address)| stream),
                Err(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("plugin did not connect within {}s", CONNECT_TIMEOUT.as_secs()),
                )),
            }
        }
        status = child.wait() => {
            let status = status?;
            drop(std::fs::remove_file(&socket_path));
            anyhow::bail!("plugin exited before connecting: {status}");
        }
    };
    let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
            drop(std::fs::remove_file(&socket_path));
            return Err(error.into());
        }
    };

    let guard = ProcessGuard::new(child, &exe_label(exe), socket_path);
    match tokio::time::timeout(CONNECT_TIMEOUT, PluginHandle::connect_io(stream)).await {
        Ok(Ok(plugin)) => Ok(plugin.with_process(guard)),
        Ok(Err(error)) => {
            drop(guard);
            Err(error)
        }
        Err(_) => {
            drop(guard);
            anyhow::bail!("plugin handshake timed out")
        }
    }
}
