//! The shell tool the workspace hands to the model.
//!
//! A command runs inside the workspace root, inside its own process group or
//! job object, and is killed with that containment once the deadline passes.

use super::{OUTPUT_LIMIT, PREFIX, files::Workspace};
use anyhow::{Context as _, Result, bail};
use ene_rpc as w;
use process_wrap::tokio::CommandWrap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io, process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// A hung command must not hold the device loop, so every call is bounded.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A killed process is given this long to be reaped before it is abandoned.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(windows)]
const SHELL: &str = "powershell";
#[cfg(windows)]
const PROGRAM: &str = "powershell.exe";
#[cfg(windows)]
const DESCRIPTION: &str = "Run a PowerShell command inside the workspace. Every command is \
                           visible to the host and passes the approval boundary.";

#[cfg(not(windows))]
const SHELL: &str = "bash";
#[cfg(not(windows))]
const PROGRAM: &str = "bash";
#[cfg(not(windows))]
const DESCRIPTION: &str = "Run a bash command inside the workspace. Every command is visible to \
                           the host and passes the approval boundary.";

#[derive(Deserialize, JsonSchema)]
struct ShellArgs {
    /// The command line to run inside the workspace.
    command: String,
}

/// Whether the shell module answers for `capability`.
pub(super) fn owns(capability: &str) -> bool {
    capability.strip_prefix(PREFIX) == Some(SHELL)
}

pub(super) fn spec(workspace: &Workspace) -> w::Capability {
    workspace.spec::<ShellArgs>(SHELL, DESCRIPTION)
}

pub(super) async fn run_shell(workspace: &Workspace, input: Value) -> Result<Value> {
    let ShellArgs { command } = workspace.arguments(input)?;
    shell(workspace, &command, COMMAND_TIMEOUT).await
}

async fn shell(workspace: &Workspace, command: &str, timeout: Duration) -> Result<Value> {
    if command.trim().is_empty() {
        bail!("a command is required");
    }
    let mut process = CommandWrap::with_new(PROGRAM, |child| {
        child
            .current_dir(workspace.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        arguments(child, command);
    });
    ene_platform_os::process::contain(&mut process);
    let mut child = process
        .spawn()
        .context("the shell for this platform is unavailable")?;
    let (Some(stdout), Some(stderr)) = (child.stdout().take(), child.stderr().take()) else {
        bail!("the shell pipes are unavailable");
    };
    let outcome = tokio::time::timeout(
        timeout,
        Box::pin(async { tokio::try_join!(child.wait(), capture(stdout), capture(stderr)) }),
    )
    .await;
    let (status, (stdout, stdout_cut), (stderr, stderr_cut)) = match outcome {
        Ok(result) => result?,
        Err(_) => {
            // `KillOnDrop` takes the whole group or job down with the child;
            // the bounded wait reaps it so the workspace leaves no zombie.
            let _killed = child.start_kill();
            let _reaped = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await;
            bail!("the command exceeded the 60 second limit");
        }
    };
    Ok(json!({
        "success": status.success(),
        "exit_code": status.code(),
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_cut || stderr_cut,
    }))
}

#[cfg(windows)]
fn arguments(child: &mut tokio::process::Command, command: &str) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    // `-EncodedCommand` takes UTF-16LE, which keeps quoting out of the way.
    let script = format!("[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); {command}");
    let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    child
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(STANDARD.encode(encoded));
}

#[cfg(not(windows))]
fn arguments(child: &mut tokio::process::Command, command: &str) {
    child.args(["--noprofile", "--norc", "-c", command]);
}

async fn capture(mut stream: impl AsyncRead + Unpin) -> io::Result<(String, bool)> {
    let mut output = Vec::new();
    (&mut stream)
        .take(OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .await?;
    let truncated = output.len() > OUTPUT_LIMIT;
    if truncated {
        output.truncate(OUTPUT_LIMIT);
        // Drain the rest so the child is never blocked on a full pipe.
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    }
    Ok((String::from_utf8_lossy(&output).into_owned(), truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn workspace() -> (tempfile::TempDir, Arc<Workspace>) {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let workspace = Workspace::open(directory.path()).expect("the workspace opens");
        (directory, Arc::new(workspace))
    }

    #[test]
    fn only_the_platform_shell_is_owned() {
        assert!(owns(&format!("{PREFIX}{SHELL}")));
        assert!(!owns(&format!("{PREFIX}read")));
        assert!(!owns("desktop.input"));
    }

    #[tokio::test]
    async fn a_request_from_another_workspace_binding_is_refused() {
        let (_directory, workspace) = workspace();
        let refused = run_shell(
            &workspace,
            json!({"workspace": "not-this-workspace", "command": "true"}),
        )
        .await;
        assert_eq!(
            refused.unwrap_err().to_string(),
            "the workspace has changed"
        );
    }

    #[tokio::test]
    async fn an_empty_command_is_refused() {
        let (_directory, workspace) = workspace();
        let refused = shell(&workspace, "   ", COMMAND_TIMEOUT).await;
        assert_eq!(refused.unwrap_err().to_string(), "a command is required");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_runs_inside_the_workspace_root() {
        let (directory, workspace) = workspace();
        std::fs::write(directory.path().join("marker.txt"), "inside").expect("a marker file");
        let output = shell(&workspace, "cat marker.txt", COMMAND_TIMEOUT)
            .await
            .expect("the command runs");
        assert_eq!(output["stdout"], "inside");
        assert_eq!(output["exit_code"], 0);
        assert_eq!(output["success"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_is_stopped_at_the_deadline() {
        let (_directory, workspace) = workspace();
        let stopped = shell(&workspace, "sleep 30", Duration::from_millis(300)).await;
        assert_eq!(
            stopped.unwrap_err().to_string(),
            "the command exceeded the 60 second limit"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_runs_inside_the_workspace_root() {
        let (directory, workspace) = workspace();
        std::fs::write(directory.path().join("marker.txt"), "inside").expect("a marker file");
        let output = shell(&workspace, "Get-Content -Raw marker.txt", COMMAND_TIMEOUT)
            .await
            .expect("the command runs");
        assert!(
            output["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("inside"),
            "{output}"
        );
        assert_eq!(output["exit_code"], 0);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_is_stopped_at_the_deadline() {
        let (_directory, workspace) = workspace();
        let stopped = shell(
            &workspace,
            "Start-Sleep -Seconds 30",
            Duration::from_secs(3),
        )
        .await;
        assert_eq!(
            stopped.unwrap_err().to_string(),
            "the command exceeded the 60 second limit"
        );
    }
}
