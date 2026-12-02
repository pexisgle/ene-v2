use anyhow::Result;
use std::{path::Path, process::Output};
use tokio::process::{ChildStdin, ChildStdout};

pub(crate) use ene_workspace::process::Child;

#[cfg(test)]
pub(crate) fn spawn(executable: &str, args: &[String]) -> Result<(Child, ChildStdin, ChildStdout)> {
    spawn_with(executable, args, None, &[])
}

/// Spawn a contained child with piped stdin and stdout for a long-lived client.
pub(crate) fn spawn_with(
    executable: &str,
    args: &[String],
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
) -> Result<(Child, ChildStdin, ChildStdout)> {
    let mut command = rmcp::transport::which_command(executable)?;
    command.args(args);
    ene_workspace::process::isolate_environment(&mut command);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    for (name, value) in extra_env {
        command.env(name, value);
    }
    ene_workspace::process::spawn(command)
}

pub(crate) async fn run_task(executable: &str, args: &[String], root: &Path) -> Result<String> {
    let mut command = rmcp::transport::which_command(executable)?;
    command.args(args).current_dir(root);
    let Output {
        status,
        stdout,
        stderr,
    } = output(command).await?;
    Ok(serde_json::json!({
        "exit_code": status.code(),
        "stdout": crate::model::truncate(&String::from_utf8_lossy(&stdout), 5000),
        "stderr": crate::model::truncate(&String::from_utf8_lossy(&stderr), 5000),
    })
    .to_string())
}

/// Run a command to completion under the same containment, keeping at most
/// 16 KiB of each stream.
pub(crate) async fn output(mut command: tokio::process::Command) -> Result<Output> {
    ene_workspace::process::isolate_environment(&mut command);
    let bounded = ene_workspace::process::output_bounded(command, 16_384).await?;
    anyhow::ensure!(!bounded.truncated, "task output exceeds limit");
    Ok(Output {
        status: bounded.status,
        stdout: bounded.stdout,
        stderr: bounded.stderr,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn retiring_a_connector_also_kills_its_child_processes() -> Result<()> {
        let script = vec!["-c".into(), "sleep 60 & printf '%s\\n' \"$!\"; wait".into()];
        let (process, _input, output) = spawn("sh", &script)?;
        let mut lines = BufReader::new(output).lines();
        let pid = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
            .await??
            .context("child pid missing")?
            .parse::<u32>()?;
        drop(process);
        let process = format!("/proc/{pid}/stat");
        tokio::time::timeout(std::time::Duration::from_secs(3), async move {
            loop {
                let running = std::fs::read_to_string(&process).is_ok_and(|status| {
                    status
                        .rsplit_once(") ")
                        .is_some_and(|(_, rest)| !rest.starts_with('Z'))
                });
                if !running {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await?;
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use anyhow::Context as _;
    use std::{io::Write as _, process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};

    const FIXTURE: &str = "process::windows_tests::job_fixture";
    const PID_MARKER: &str = "ene-job-child=";

    #[tokio::test]
    async fn retiring_a_connector_terminates_its_job_object() -> Result<()> {
        let executable = std::env::current_exe()?;
        let executable = executable.to_str().context("test executable path")?;
        let args = ["--ignored", "--nocapture", "--exact", FIXTURE].map(str::to_owned);
        let (process, input, output) = spawn(executable, &args)?;
        drop(input);
        let mut lines = BufReader::new(output).lines();
        let pid = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(line) = lines.next_line().await? {
                if let Some((_, value)) = line.split_once(PID_MARKER) {
                    return Ok::<_, anyhow::Error>(value.trim().parse::<u32>()?);
                }
            }
            anyhow::bail!("fixture exited without reporting its child")
        })
        .await
        .context("fixture did not report its child")??;
        assert!(running(pid).await?);
        drop(process);
        tokio::time::timeout(Duration::from_secs(15), async move {
            while running(pid).await? {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("fixture child remained alive after the job closed")??;
        Ok(())
    }

    #[test]
    #[ignore = "launched by the Windows Job Object test"]
    fn job_fixture() -> Result<()> {
        if !std::env::args().any(|arg| arg == FIXTURE) {
            return Ok(());
        }
        let mut child = std::process::Command::new("ping.exe")
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        writeln!(std::io::stdout().lock(), "{PID_MARKER}{}", child.id())?;
        child.wait()?;
        Ok(())
    }

    async fn running(pid: u32) -> Result<bool> {
        let filter = format!("PID eq {pid}");
        let output = tokio::process::Command::new("tasklist.exe")
            .args(["/fi", &filter, "/fo", "csv", "/nh"])
            .kill_on_drop(true)
            .output()
            .await?;
        anyhow::ensure!(output.status.success(), "tasklist failed");
        let field = format!("\"{pid}\"");
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.split(',').nth(1) == Some(field.as_str())))
    }
}
