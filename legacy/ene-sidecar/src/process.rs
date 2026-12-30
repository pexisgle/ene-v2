//! Contained child processes.
//!
//! A command runs in its own process group or job object, inherits only an
//! explicit allowlist of ambient variables, and is killed and reaped if the
//! owner drops it. Output is drained and truncated, never buffered whole.

use anyhow::{Context as _, Result, bail};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    process::{ChildStdin, ChildStdout, Command},
};

/// Variables a child may inherit. Everything else is cleared.
#[cfg(windows)]
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "PATHEXT",
    "COMSPEC",
    "WINDIR",
    "SystemRoot",
    "SystemDrive",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "USERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

#[cfg(not(windows))]
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "PWD",
    // The desktop session a graphical program belongs to.
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// A command that keeps the child and its descendants in one group or job, which
/// dies when its owner drops it.
pub fn contained(command: Command) -> CommandWrap {
    let mut command = CommandWrap::from(command);
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        // The job wrapper takes its creation flags from the registered wrapper,
        // so the flags must be registered rather than set on the command.
        command.wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::CREATE_NO_WINDOW.0,
        ));
        command.wrap(process_wrap::tokio::JobObject);
    }
    command.wrap(KillOnDrop);
    command
}

/// Prepares `program` with the allowlisted environment, in `cwd` when there is
/// one. A bare name is found as a shell would find it, a Windows `.cmd` included.
pub fn prepare(program: impl AsRef<OsStr>, cwd: Option<&Path>) -> Command {
    let program = program.as_ref();
    let mut command = match which::which(program) {
        Ok(found) => Command::new(found),
        Err(_) => Command::new(program),
    };
    let inherited = ENV_ALLOWLIST
        .iter()
        .filter_map(|name| Some((name, std::env::var_os(name)?)));
    command.env_clear().envs(inherited);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
}

/// A spawned child that is killed and reaped when it is dropped.
pub struct Child(Option<Box<dyn ChildWrapper>>);

impl std::fmt::Debug for Child {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Child").field(&self.0.is_some()).finish()
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let killed = child.start_kill();
            tokio::spawn(async move {
                drop(killed);
                drop(child.wait().await);
            });
        }
    }
}

impl Child {
    fn inner_mut(&mut self) -> Result<&mut dyn ChildWrapper> {
        Ok(self.0.as_mut().context("child missing")?.inner_mut())
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        match self.0.as_mut() {
            Some(child) => child.wait().await,
            None => Err(io::Error::other("child missing")),
        }
    }

    /// Whether it still runs.
    pub fn running(&mut self) -> bool {
        self.0
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    /// Kills it and waits until it is gone, and with it its hold on its files.
    pub async fn stop(mut self) {
        if let Some(mut child) = self.0.take()
            && let Err(error) = Box::into_pin(child.kill()).await
        {
            tracing::warn!(%error, "a child process could not be stopped");
        }
    }
}

/// A port nothing listens on, for a server about to start.
pub fn free_port() -> io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// Starts a child nobody talks to over its standard streams.
pub fn start(mut command: Command) -> Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_child(command)
}

/// Spawn with piped stdin and stdout and no stderr, for a long-lived client.
pub fn spawn(mut command: Command) -> Result<(Child, ChildStdin, ChildStdout)> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn_child(command)?;
    let inner = child.inner_mut()?;
    let input = inner.stdin().take().context("child stdin missing")?;
    let output = inner.stdout().take().context("child stdout missing")?;
    Ok((child, input, output))
}

/// Everything one bounded child produced.
#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

impl Output {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Runs a command that reads `input` to completion, keeping at most `limit` bytes
/// of each stream.
///
/// The rest is drained rather than failed, so a chatty child never blocks on a
/// full pipe or loses its exit status. One that ends without reading its input
/// still answers. One that takes longer than `time` is stopped.
pub async fn output(
    mut command: Command,
    input: &[u8],
    limit: usize,
    time: Duration,
) -> Result<Output> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_child(command)?;
    let inner = child.inner_mut()?;
    let mut stdin = inner.stdin().take().context("child stdin missing")?;
    let stdout = inner.stdout().take().context("child stdout missing")?;
    let stderr = inner.stderr().take().context("child stderr missing")?;
    let write = async move {
        match stdin.write_all(input).await {
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error),
            _ => Ok(()),
        }
    };
    let ended = tokio::time::timeout(time, async {
        tokio::try_join!(
            write,
            child.wait(),
            capture(stdout, limit),
            capture(stderr, limit)
        )
    });
    let Ok(ended) = ended.await else {
        child.stop().await;
        bail!("the command took longer than {time:?}");
    };
    let ((), status, (stdout, stdout_cut), (stderr, stderr_cut)) = ended?;
    Ok(Output {
        status,
        stdout,
        stderr,
        truncated: stdout_cut || stderr_cut,
    })
}

fn spawn_child(command: Command) -> Result<Child> {
    Ok(Child(Some(contained(command).spawn()?)))
}

async fn capture(mut stream: impl AsyncRead + Unpin, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut output = Vec::new();
    (&mut stream)
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    let truncated = output.len() > limit;
    if truncated {
        output.truncate(limit);
        // Drain the rest so the child is never blocked on a full pipe.
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    }
    Ok((output, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    /// Longer than anything here takes.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// The platform shell, told to run `script`.
    fn shell(script: &str) -> Command {
        #[cfg(unix)]
        let (program, args) = ("sh", ["-c", script]);
        #[cfg(windows)]
        let (program, args) = (
            "powershell.exe",
            [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ],
        );
        let mut command = prepare(program, None);
        command.args(args);
        command
    }

    /// Whether a process with this id still runs; a zombie no longer does.
    fn is_running(pid: u32) -> Result<bool> {
        let pid = Pid::from_u32(pid);
        let mut system = System::new()?;
        let nothing_more = ProcessRefreshKind::nothing();
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, nothing_more);
        let process = system.process(pid);
        Ok(process.is_some_and(|process| process.status() != ProcessStatus::Zombie))
    }

    /// A dropped child takes the processes it started with it.
    #[tokio::test]
    async fn a_dropped_child_takes_its_own_children_with_it() -> Result<()> {
        #[cfg(unix)]
        let script = "sleep 60 & echo $!; wait";
        #[cfg(windows)]
        // No cmdlet: loading the first one can take a minute on a CI machine.
        let script = "$ping = [Diagnostics.ProcessStartInfo]@{
                FileName = 'ping'; Arguments = '-n 60 127.0.0.1'; UseShellExecute = $false }
            [Console]::Out.WriteLine([Diagnostics.Process]::Start($ping).Id)
            [Threading.Thread]::Sleep(60000)";

        let (child, _input, output) = spawn(shell(script))?;
        let mut lines = BufReader::new(output).lines();
        // The grandchild writes into the same output; read until a line is an id.
        let pid = tokio::time::timeout(PATIENCE, async {
            while let Some(line) = lines.next_line().await? {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    return Ok::<_, anyhow::Error>(pid);
                }
            }
            bail!("no process id in the output")
        })
        .await
        .context("the child did not report a process id")??;

        assert!(is_running(pid)?, "process {pid} should be running");
        drop(child);
        tokio::time::timeout(PATIENCE, async {
            while is_running(pid)? {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(())
        })
        .await
        .context("the grandchild outlived its parent")?
    }

    /// A child gets only what the allowlist names and what the caller gives it.
    #[tokio::test]
    async fn a_child_gets_what_it_is_given_and_what_the_allowlist_names() -> Result<()> {
        // Cargo sets this for every test process; it is not on the allowlist.
        assert!(
            std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
            "Cargo sets CARGO_MANIFEST_DIR for tests"
        );
        let path = std::env::var("PATH").context("PATH is not set")?;

        #[cfg(unix)]
        let script = "printf '%s\\n%s\\n%s' \"${CARGO_MANIFEST_DIR:-}\" \"$ENE_GIVEN\" \"$PATH\"";
        #[cfg(windows)]
        let script = "[Console]::Out.Write(\"$env:CARGO_MANIFEST_DIR`n$env:ENE_GIVEN`n$env:PATH\")";

        let mut command = shell(script);
        command.env("ENE_GIVEN", "given");
        let output = output(command, b"", 4096, PATIENCE).await?;

        let text = output.stdout_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, ["", "given", path.as_str()]);
        Ok(())
    }

    /// Output past the limit is cut and the rest drained, so the child exits.
    #[tokio::test]
    async fn output_beyond_the_limit_is_truncated_and_drained() -> Result<()> {
        #[cfg(unix)]
        let script = "i=0; while [ $i -lt 5000 ]; do printf y; i=$((i+1)); done";
        #[cfg(windows)]
        let script = "[Console]::Out.Write('y' * 5000)";
        let limit = 1024;
        let output = output(shell(script), b"", limit, PATIENCE).await?;
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), limit);
        assert!(output.stdout.iter().all(|byte| *byte == b'y'));
        assert!(output.status.success(), "{}", output.stderr_text());
        Ok(())
    }
}
