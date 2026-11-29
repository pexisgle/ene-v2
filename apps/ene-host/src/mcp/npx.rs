//! Windows-safe `npx` resolution for stdio MCP servers.
//!
//! `npx` is normally installed as a `npx.cmd` shim, and starting a `.cmd` needs
//! a shell, which reopens the console window the host suppresses. Running the
//! bundled `npx-cli.js` with `node.exe` keeps the server a plain executable that
//! `crate::process` can contain in its job object without a window.

use anyhow::Result;
#[cfg(windows)]
use anyhow::bail;
#[cfg(windows)]
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(windows)]
/// Suppresses the console window a Windows child process would otherwise open.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const NPX_DIRECT_BOOTSTRAP_JS: &str = include_str!("npx_bootstrap.js");

/// Returns true when `command` refers to `npx` (bare name or path, with or
/// without a Windows wrapper extension).
#[cfg(any(windows, test))]
fn is_npx_command(command: &str) -> bool {
    let base = command_basename(command.trim());
    ["npx", "npx.cmd", "npx.ps1", "npx.exe"]
        .iter()
        .any(|candidate| base.eq_ignore_ascii_case(candidate))
}

#[cfg(any(windows, test))]
fn command_basename(command: &str) -> &str {
    command.rsplit(['/', '\\']).next().unwrap_or(command)
}

/// The executable and arguments to spawn for `command`. Windows resolves `npx`
/// to `node.exe -e <bootstrap> -- <npx-cli.js>`; every other command, and every
/// other platform, spawns exactly as declared.
pub(crate) async fn launch(
    command: &str,
    args: &[String],
    extra_env: &[(String, String)],
) -> Result<(String, Vec<String>)> {
    #[cfg(windows)]
    if is_npx_command(command) {
        return resolve(command, args, extra_env).await;
    }
    #[cfg(not(windows))]
    let _ = extra_env;
    Ok((command.to_owned(), args.to_vec()))
}

#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum NpxLaunch {
    NodeCli {
        node_exe: PathBuf,
        npx_cli_js: PathBuf,
    },
    DirectExecutable(PathBuf),
}

#[cfg(windows)]
async fn resolve(
    command: &str,
    args: &[String],
    extra_env: &[(String, String)],
) -> Result<(String, Vec<String>)> {
    let path_dirs: Vec<PathBuf> = effective_env(extra_env, "PATH")
        .map_or_else(Vec::new, |value| std::env::split_paths(&value).collect());
    let appdata = effective_env(extra_env, "APPDATA");
    let (program, mut launch_args) =
        match resolve_launch(command, &path_dirs, appdata.as_deref()).await? {
            NpxLaunch::NodeCli {
                node_exe,
                npx_cli_js,
            } => (
                node_exe.to_string_lossy().into_owned(),
                vec![
                    "-e".to_owned(),
                    NPX_DIRECT_BOOTSTRAP_JS.to_owned(),
                    "--".to_owned(),
                    npx_cli_js.to_string_lossy().into_owned(),
                ],
            ),
            NpxLaunch::DirectExecutable(program) => {
                (program.to_string_lossy().into_owned(), Vec::new())
            }
        };
    launch_args.extend(args.iter().cloned());
    Ok((program, launch_args))
}

#[cfg(windows)]
fn effective_env(overrides: &[(String, String)], name: &str) -> Option<std::ffi::OsString> {
    if let Some((_, value)) = overrides
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        return Some(std::ffi::OsString::from(value));
    }
    std::env::var_os(name)
}

#[cfg(windows)]
async fn resolve_launch(
    raw_command: &str,
    path_dirs: &[PathBuf],
    appdata: Option<&OsStr>,
) -> Result<NpxLaunch> {
    let trimmed = raw_command.trim();
    let explicit_path = Path::new(trimmed);
    let explicit_dir = explicit_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty());

    let mut npx_dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = explicit_dir {
        push_unique_dir(&mut npx_dirs, dir.to_path_buf());
    }
    for dir in path_dirs {
        if has_any_file(dir, &["npx.cmd", "npx.ps1", "npx.exe", "npx"]) {
            push_unique_dir(&mut npx_dirs, dir.clone());
        }
    }

    if let Some(mut node) = find_node_exe(explicit_dir, &npx_dirs, path_dirs) {
        let mut candidate_dirs: Vec<PathBuf> = Vec::new();
        if let Some(dir) = explicit_dir {
            push_unique_dir(&mut candidate_dirs, dir.to_path_buf());
        }
        if let Some(dir) = node.parent() {
            push_unique_dir(&mut candidate_dirs, dir.to_path_buf());
        }
        for dir in &npx_dirs {
            push_unique_dir(&mut candidate_dirs, dir.clone());
        }
        if find_bundled_npx_cli(&candidate_dirs).is_none()
            && let Some(real_node) = probe_node_exec_path(&node).await
        {
            if let Some(dir) = real_node.parent() {
                push_unique_dir(&mut candidate_dirs, dir.to_path_buf());
            }
            node = real_node;
        }
        if let Some(prefix_js) = find_bundled_npm_prefix(&candidate_dirs)
            && let Some(prefix) = probe_npm_prefix(&node, &prefix_js).await
        {
            let cli = npm_npx_cli_in(&prefix);
            if cli.is_file() {
                return Ok(NpxLaunch::NodeCli {
                    node_exe: node,
                    npx_cli_js: cli,
                });
            }
        }
        if let Some(cli) = find_bundled_npx_cli(&candidate_dirs) {
            return Ok(NpxLaunch::NodeCli {
                node_exe: node,
                npx_cli_js: cli,
            });
        }
        if let Some(appdata) = appdata {
            let cli = npm_npx_cli_in(&Path::new(appdata).join("npm"));
            if cli.is_file() {
                return Ok(NpxLaunch::NodeCli {
                    node_exe: node,
                    npx_cli_js: cli,
                });
            }
        }
    }

    if explicit_dir.is_some()
        && explicit_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && explicit_path.is_file()
    {
        return Ok(NpxLaunch::DirectExecutable(explicit_path.to_path_buf()));
    }
    if let Some(npx_exe) = find_file_in_dirs(path_dirs, "npx.exe") {
        return Ok(NpxLaunch::DirectExecutable(npx_exe));
    }
    if explicit_dir.is_some()
        && explicit_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
        && explicit_path.is_file()
    {
        return Ok(NpxLaunch::DirectExecutable(explicit_path.to_path_buf()));
    }
    if let Some(npx_cmd) = find_file_in_dirs(path_dirs, "npx.cmd") {
        return Ok(NpxLaunch::DirectExecutable(npx_cmd));
    }
    bail!("`{raw_command}` needs npx-cli.js next to node.exe, or an npx.exe on PATH")
}

#[cfg(windows)]
fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs
        .iter()
        .any(|existing| existing.as_os_str().eq_ignore_ascii_case(dir.as_os_str()))
    {
        dirs.push(dir);
    }
}

#[cfg(windows)]
fn has_any_file(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|name| dir.join(name).is_file())
}

#[cfg(windows)]
fn find_file_in_dirs(dirs: &[PathBuf], file_name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(file_name))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn find_node_exe(
    explicit_dir: Option<&Path>,
    npx_dirs: &[PathBuf],
    path_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(dir) = explicit_dir {
        let candidate = dir.join("node.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(found) = find_file_in_dirs(npx_dirs, "node.exe") {
        return Some(found);
    }
    find_file_in_dirs(path_dirs, "node.exe")
}

#[cfg(windows)]
fn npm_npx_cli_in(root: &Path) -> PathBuf {
    root.join("node_modules")
        .join("npm")
        .join("bin")
        .join("npx-cli.js")
}

#[cfg(windows)]
fn npm_prefix_js_in(root: &Path) -> PathBuf {
    root.join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-prefix.js")
}

#[cfg(windows)]
fn find_bundled_npx_cli(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| npm_npx_cli_in(dir))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn find_bundled_npm_prefix(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| npm_prefix_js_in(dir))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
async fn run_node_probe(node_exe: &Path, args: &[&OsStr]) -> Option<PathBuf> {
    let mut command = tokio::process::Command::new(node_exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().find(|line| !line.trim().is_empty())?.trim();
    let path = PathBuf::from(line);
    (!path.as_os_str().is_empty()).then_some(path)
}

#[cfg(windows)]
async fn probe_node_exec_path(node_exe: &Path) -> Option<PathBuf> {
    let resolved = run_node_probe(
        node_exe,
        &[OsStr::new("-p"), OsStr::new("process.execPath")],
    )
    .await?;
    resolved.is_file().then_some(resolved)
}

#[cfg(windows)]
async fn probe_npm_prefix(node_exe: &Path, prefix_js: &Path) -> Option<PathBuf> {
    let prefix = run_node_probe(node_exe, &[prefix_js.as_os_str()]).await?;
    prefix.is_dir().then_some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_npx_variants_and_rejects_unrelated_commands() {
        for command in [
            "npx",
            "NPX",
            "npx.cmd",
            "NPX.CMD",
            "npx.ps1",
            "npx.exe",
            r"C:\Program Files\nodejs\npx.cmd",
            r"C:\Program Files\nodejs\npx.ps1",
            "D:/tools/node/npx",
            "  npx.cmd  ",
        ] {
            assert!(
                is_npx_command(command),
                "expected `{command}` to be treated as npx"
            );
        }
        for command in ["node", "npm", "npx2", "my-npx", "cmd", "python3", ""] {
            assert!(
                !is_npx_command(command),
                "expected `{command}` not to be treated as npx"
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn resolves_the_node_cli_pair_for_a_bundled_node() -> Result<()> {
        let root = tempfile::tempdir()?;
        let node_dir = root.path().join("nodejs");
        let node_exe = node_dir.join("node.exe");
        let cli_js = npm_npx_cli_in(&node_dir);
        std::fs::create_dir_all(cli_js.parent().unwrap_or(&node_dir))?;
        std::fs::write(&node_exe, b"")?;
        std::fs::write(&cli_js, b"")?;
        let launch = resolve_launch("npx", std::slice::from_ref(&node_dir), None).await?;
        assert_eq!(
            launch,
            NpxLaunch::NodeCli {
                node_exe,
                npx_cli_js: cli_js,
            }
        );
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_unresolved_npx_reports_a_configuration_error() -> Result<()> {
        let root = tempfile::tempdir()?;
        let empty = root.path().join("empty");
        std::fs::create_dir_all(&empty)?;
        let error = resolve_launch("npx", &[empty], None)
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("npx-cli.js"), "{error}");
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn non_windows_spawns_the_declared_command() -> Result<()> {
        let args = vec!["--yes".to_owned(), "pkg".to_owned()];
        assert_eq!(launch("npx", &args, &[]).await?, ("npx".to_owned(), args));
        Ok(())
    }
}
