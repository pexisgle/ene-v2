//! Where the host is, and the local one this desktop keeps running.

use super::Clients;
use anyhow::{Context as _, Result, ensure};
use ene_rpc::{self as w, HostTarget};
use private_fs::{Durability, PrivateDir};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt as _, process::Child, sync::watch};

const REMOTE_FILE: &str = "remote.json";
/// How long a host that stopped is left alone before it is started again.
const RESTART: Duration = Duration::from_secs(5);
/// How long a host may take to shut down.
const SHUTDOWN: Duration = Duration::from_secs(5);

pub(crate) struct Home {
    /// The file a host on this machine publishes its address in.
    pub discovery: PathBuf,
    /// Whether this launch was told which host to use, over a saved remote one.
    pub pinned: bool,
    pub remote: Remote,
    /// The `ene-host` to keep running, when this desktop starts its own.
    pub executable: Option<PathBuf>,
    /// The development folder that host keeps its state in.
    pub dev_host: Option<PathBuf>,
    pub process: Option<Process>,
}

/// A host this desktop started.
pub(crate) struct Process {
    child: Child,
    started: Instant,
}

/// The remote host the person saved, which is used instead of the local one.
#[derive(Clone)]
pub(crate) struct Remote {
    /// The folder nobody else reads, since the token is in it.
    folder: PathBuf,
    /// The address, for the settings to show. The token never leaves the file.
    endpoint: watch::Sender<Option<String>>,
}

impl Remote {
    pub(crate) fn open(folder: PathBuf) -> Self {
        let saved = read(&folder.join(REMOTE_FILE)).ok();
        let endpoint = watch::Sender::new(saved.map(|target| target.endpoint));
        Self { folder, endpoint }
    }

    pub(crate) fn watch(&self) -> watch::Receiver<Option<String>> {
        self.endpoint.subscribe()
    }

    /// Saves the remote host to use from now on, or forgets it.
    pub(crate) fn save(&self, target: Option<&HostTarget>) -> Result<()> {
        if let Some(target) = target {
            ensure!(
                w::is_remote_endpoint(&target.endpoint),
                "remote endpoint rejected"
            );
            ensure!(!target.token.is_empty(), "remote host token required");
            std::fs::create_dir_all(self.folder.parent().context("no settings folder")?)?;
            let folder = PrivateDir::ensure(&self.folder)?;
            folder.write_atomic_durable(REMOTE_FILE, &serde_json::to_vec(target)?)?;
        } else if self.folder.join(REMOTE_FILE).exists() {
            PrivateDir::ensure(&self.folder)?.remove_file(REMOTE_FILE, Durability::None)?;
        }
        let endpoint = target.map(|target| target.endpoint.clone());
        self.endpoint.send_replace(endpoint);
        Ok(())
    }
}

fn read(path: &Path) -> Result<HostTarget> {
    let file = std::fs::File::open(path)?;
    private_fs::verify(&file)?;
    Ok(serde_json::from_reader(file)?)
}

impl Home {
    /// The saved remote host's file, when this launch uses it.
    fn remote(&self) -> Option<PathBuf> {
        let file = self.remote.folder.join(REMOTE_FILE);
        (!self.pinned && file.is_file()).then_some(file)
    }

    fn target(&self) -> Result<HostTarget> {
        read(self.remote().as_deref().unwrap_or(&self.discovery))
    }

    pub(super) fn clients(&self) -> Result<Clients> {
        let HostTarget { endpoint, token } = self.target()?;
        let (transport, config) = w::connect(&endpoint, &token)?;
        Ok(Clients::new(transport, config))
    }

    /// Starts this desktop's own host unless it runs, or a remote one is used.
    pub(super) fn keep_running(&mut self, device: &str) {
        let Some(executable) = &self.executable else {
            return;
        };
        let settled = self.process.as_mut().is_some_and(|process| {
            matches!(process.child.try_wait(), Ok(None)) || process.started.elapsed() < RESTART
        });
        if settled || self.remote().is_some() {
            return;
        }
        let mut command = tokio::process::Command::new(executable);
        command
            .args(["--exit-on-stdin-eof", "--desktop", device])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());
        if let Some(runtime) = self.discovery.parent() {
            command.env("ENE_HOST_RUNTIME_DIR", runtime);
        }
        if let Some(dir) = &self.dev_host {
            // The host keeps the same development state even when this desktop
            // was started without cargo to set the variable.
            command.env("ENE_DEV_HOST_DIR", dir);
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
            Ok(child) => {
                self.process = Some(Process {
                    child,
                    started: Instant::now(),
                });
            }
            Err(error) => tracing::warn!(%error, "the local host could not be started"),
        }
    }

    /// Stops this desktop's own host, unless it `stays`.
    pub(super) async fn shutdown(self, stays: bool) {
        let Some(Process { mut child, .. }) = self.process else {
            return;
        };
        if stays && detach(&mut child).await.is_ok() {
            return;
        }
        // Waiting closes the child's stdin, which requests graceful shutdown.
        let stopped = tokio::time::timeout(SHUTDOWN, child.wait()).await;
        if stopped.is_ok_and(|status| status.is_ok()) {
            return;
        }
        tracing::warn!("local host did not shut down cleanly, stopping it");
        if let Err(error) = child.kill().await {
            tracing::warn!(%error, "local host could not be stopped");
        }
    }
}

/// Lets a host run on without this desktop.
async fn detach(child: &mut Child) -> std::io::Result<()> {
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(b"detach\n").await?;
        stdin.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(endpoint: &str) -> HostTarget {
        HostTarget {
            endpoint: endpoint.into(),
            token: "fixture-token".into(),
        }
    }

    #[test]
    fn a_saved_remote_host_is_used_unless_the_launch_names_one() -> Result<()> {
        const LOCAL: &str = "http://127.0.0.1:1234/rpc";
        const REMOTE: &str = "https://ene.example.com/rpc";
        let root = tempfile::tempdir()?;
        let runtime = root.path().join("runtime");
        PrivateDir::ensure(&runtime)?
            .write_atomic_durable("connection.json", &serde_json::to_vec(&target(LOCAL))?)?;
        let remote = Remote::open(root.path().join("private"));
        let mut home = Home {
            discovery: runtime.join("connection.json"),
            pinned: false,
            remote: remote.clone(),
            executable: None,
            dev_host: None,
            process: None,
        };
        assert_eq!(home.target()?.endpoint, LOCAL);

        // One on this machine is found by itself, so it is never saved.
        assert!(remote.save(Some(&target(LOCAL))).is_err());
        remote.save(Some(&target(REMOTE)))?;
        let reopened = Remote::open(root.path().join("private"));
        assert_eq!(reopened.watch().borrow().as_deref(), Some(REMOTE));
        assert_eq!(home.target()?.endpoint, REMOTE);
        assert_eq!(home.target()?.token, "fixture-token");

        home.pinned = true;
        assert_eq!(home.target()?.endpoint, LOCAL);
        home.pinned = false;
        remote.save(None)?;
        assert_eq!(home.target()?.endpoint, LOCAL);
        assert_eq!(*remote.watch().borrow(), None);
        Ok(())
    }
}
