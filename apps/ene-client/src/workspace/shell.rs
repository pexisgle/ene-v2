//! The shell tool the workspace hands to the model.
//!
//! The environment allowlist, the process group or job object and the bounded
//! output all come from `ene_workspace::process`, so a command runs and is
//! killed exactly as the host runs one.

use super::{PREFIX, files::Workspace};
use anyhow::{Result, bail};
use ene_rpc as w;
use ene_workspace::process;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

/// A hung command must not hold the device loop, so every call is bounded.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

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
    // The call runs whatever the `command` argument says, so that argument is
    // the subject a rule pattern sees: never the capability's name. A command
    // is approved per command, so it is not one to grant before the person
    // says so.
    w::Capability {
        subjects: vec![w::CapabilitySubject {
            argument: "command".into(),
            kind: w::SubjectKind::Command.into(),
            ..Default::default()
        }],
        default_granted: false,
        ..workspace.spec::<ShellArgs>(SHELL, "作業フォルダーでコマンドを実行する", DESCRIPTION)
    }
}

pub(super) async fn run_shell(workspace: &Workspace, input: Value) -> Result<super::Output> {
    let ShellArgs { command } = workspace.arguments(input)?;
    shell(workspace, &command, COMMAND_TIMEOUT).await
}

async fn shell(workspace: &Workspace, command: &str, timeout: Duration) -> Result<super::Output> {
    if command.trim().is_empty() {
        bail!("a command is required");
    }
    let mut prepared = process::prepare(PROGRAM, Some(workspace.path()));
    arguments(&mut prepared, command);
    // `output_bounded` owns a `KillOnDrop` child, so a dropped run takes the
    // whole group or job down and reaps it.
    let output = match tokio::time::timeout(
        timeout,
        process::output_bounded(prepared, ene_workspace::OUTPUT_LIMIT),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => bail!("the command exceeded the 60 second limit"),
    };
    Ok(json!({
        "success": output.status.success(),
        "exit_code": output.status.code(),
        "stdout": output.stdout_text(),
        "stderr": output.stderr_text(),
        "truncated": output.truncated,
    })
    .into())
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
        assert!(!owns("plugin.party.spin"));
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
        assert_eq!(output.metadata["stdout"], "inside");
        assert_eq!(output.metadata["exit_code"], 0);
        assert_eq!(output.metadata["success"], true);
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
            output.metadata["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("inside"),
            "{}",
            output.metadata
        );
        assert_eq!(output.metadata["exit_code"], 0);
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
