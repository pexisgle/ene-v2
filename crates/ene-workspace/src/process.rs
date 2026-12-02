//! Contained child processes for the workspace.
//!
//! A command runs in its own process group or job object, inherits only an
//! explicit allowlist of ambient variables, and is killed and reaped if the
//! owner drops it. Output is drained and truncated, never buffered whole.

use anyhow::{Context as _, Result};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{ChildStdin, ChildStdout},
};

/// Variables a child may inherit. Everything else is cleared.
#[cfg(windows)]
pub const ENV_ALLOWLIST: &[&str] = &[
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
    // `CreationFlags(CREATE_NO_WINDOW)` keeps the child off the desktop.
    "PROCESSOR_ARCHITECTURE",
];

#[cfg(not(windows))]
pub const ENV_ALLOWLIST: &[&str] = &[
    "PATH", "HOME", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TZ", "USER", "LOGNAME", "SHELL",
    "TMPDIR", "PWD",
];

/// Keep the child and its descendants in one group or job that dies on drop.
pub fn contain(command: &mut CommandWrap) {
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        // The job wrapper takes its creation flags from the registered wrapper,
        // so the flags must be registered rather than set on the command.
        command.wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::CREATE_NO_WINDOW,
        ));
        command.wrap(process_wrap::tokio::JobObject);
    }
    command.wrap(KillOnDrop);
}

/// Clear the inherited environment and restore only the allowlist.
pub fn isolate_environment(command: &mut tokio::process::Command) {
    command.env_clear();
    for name in ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

/// Build a contained command: allowlisted environment, optional working
/// directory, then the caller's extra variables.
pub fn prepare(
    program: impl AsRef<OsStr>,
    cwd: Option<&Path>,
    extra_env: &[(&str, &str)],
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    isolate_environment(&mut command);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    for (name, value) in extra_env {
        command.env(name, value);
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
    pub fn inner_mut(&mut self) -> Result<&mut dyn ChildWrapper> {
        Ok(self.0.as_mut().context("child missing")?.inner_mut())
    }

    pub fn id(&self) -> Option<u32> {
        self.0.as_ref()?.id()
    }

    pub fn start_kill(&mut self) -> io::Result<()> {
        match self.0.as_mut() {
            Some(child) => child.start_kill(),
            None => Ok(()),
        }
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        match self.0.as_mut() {
            Some(child) => child.wait().await,
            None => Err(io::Error::other("child missing")),
        }
    }
}

/// Spawn with piped stdin and stdout and no stderr, for a long-lived client.
pub fn spawn(command: tokio::process::Command) -> Result<(Child, ChildStdin, ChildStdout)> {
    let mut command = command;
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
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

impl BoundedOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Run a command to completion, keeping at most `limit` bytes of each stream.
///
/// The rest is drained rather than failed, so a chatty child never blocks on a
/// full pipe or loses its exit status.
pub async fn output_bounded(
    command: tokio::process::Command,
    limit: usize,
) -> Result<BoundedOutput> {
    let mut command = command;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_child(command)?;
    let (stdout, stderr) = {
        let inner = child.inner_mut()?;
        (
            inner.stdout().take().context("child stdout missing")?,
            inner.stderr().take().context("child stderr missing")?,
        )
    };
    let (status, (stdout, stdout_cut), (stderr, stderr_cut)) =
        tokio::try_join!(child.wait(), capture(stdout, limit), capture(stderr, limit))?;
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        truncated: stdout_cut || stderr_cut,
    })
}

fn spawn_child(command: tokio::process::Command) -> Result<Child> {
    let mut command = CommandWrap::from(command);
    contain(&mut command);
    Ok(Child(Some(command.spawn()?)))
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

    /// The platform shell and the argument that makes it run one command.
    fn shell(script: &str) -> tokio::process::Command {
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
        let mut command = prepare(program, None, &[]);
        command.args(args);
        command
    }

    #[test]
    fn only_allowlisted_variables_survive_the_isolation() {
        let mut command = tokio::process::Command::new("ignored");
        command.env("ENE_OUTSIDE_ALLOWLIST", "1");
        isolate_environment(&mut command);
        command.env("ENE_CALLER_SUPPLIED", "1");
        let names: Vec<String> = command
            .as_std()
            .get_envs()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|name| {
            name == "ENE_CALLER_SUPPLIED"
                || ENV_ALLOWLIST
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
        }));
        assert!(names.iter().any(|name| name == "ENE_CALLER_SUPPLIED"));
        assert!(names.iter().any(|name| name == "PATH"));
    }

    #[test]
    fn an_allowlisted_parent_variable_is_restored() {
        let Ok(expected) = std::env::var("PATH") else {
            return;
        };
        let mut command = tokio::process::Command::new("ignored");
        isolate_environment(&mut command);
        let restored = command
            .as_std()
            .get_envs()
            .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned());
        assert_eq!(restored, Some(expected));
    }

    #[tokio::test]
    async fn a_child_does_not_see_a_variable_outside_the_allowlist() -> Result<()> {
        let Some(name) = ambient_outsider() else {
            return Ok(());
        };
        #[cfg(unix)]
        let script = format!("printf '%s' \"${{{name}:-absent}}\"");
        #[cfg(windows)]
        let script = format!("if ($env:{name}) {{ 'present' }} else {{ 'absent' }}");
        let output = output_bounded(shell(&script), crate::OUTPUT_LIMIT).await?;
        assert_eq!(output.stdout_text().trim(), "absent");
        Ok(())
    }

    #[tokio::test]
    async fn output_beyond_the_limit_is_truncated_and_drained() -> Result<()> {
        #[cfg(unix)]
        let script = "i=0; while [ $i -lt 5000 ]; do printf y; i=$((i+1)); done";
        #[cfg(windows)]
        let script = "[Console]::Out.Write('y' * 5000)";
        let limit = 1024;
        let output = output_bounded(shell(script), limit).await?;
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), limit);
        assert!(output.stdout.iter().all(|byte| *byte == b'y'));
        assert!(output.status.success(), "{}", output.stderr_text());
        Ok(())
    }

    /// An ambient variable the child is not allowed to inherit.
    fn ambient_outsider() -> Option<String> {
        std::env::vars()
            .find(|(name, _)| {
                name.chars()
                    .all(|character| character.is_ascii_alphanumeric())
                    && !ENV_ALLOWLIST
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(name))
            })
            .map(|(name, _)| name)
    }
}
