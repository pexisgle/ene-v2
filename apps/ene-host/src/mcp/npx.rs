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
const NPX_CLI: &str = "node_modules/npm/bin/npx-cli.js";
#[cfg(windows)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const NPX_DIRECT_BOOTSTRAP_JS: &str = include_str!("npx_bootstrap.js");

/// Returns true when `command` refers to `npx` (bare name or path, with or
/// without a Windows wrapper extension).
pub(super) fn is_npx_command(command: &str) -> bool {
    let base = command
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    ["npx", "npx.cmd", "npx.ps1", "npx.exe"]
        .iter()
        .any(|candidate| base.eq_ignore_ascii_case(candidate))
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
    let (program, mut launch_args) = match resolve_launch(command, extra_env).await? {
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

/// The directories on the connection's effective `PATH`, in search order.
#[cfg(windows)]
fn search_dirs(overrides: &[(String, String)]) -> Vec<PathBuf> {
    effective_env(overrides, "PATH")
        .map_or_else(Vec::new, |value| std::env::split_paths(&value).collect())
}

/// Every match for `name` in exactly these directories, in the order a shell
/// would try them: `PATHEXT` decides between `npx.exe` and `npx.cmd`.
#[cfg(windows)]
fn which_all(dirs: &[PathBuf], name: &str) -> Vec<PathBuf> {
    if dirs.is_empty() {
        return Vec::new();
    }
    let Ok(paths) = std::env::join_paths(dirs) else {
        return Vec::new();
    };
    which::which_in_all(name, Some(paths), ".").map_or_else(|_| Vec::new(), Iterator::collect)
}

#[cfg(windows)]
async fn resolve_launch(raw_command: &str, extra_env: &[(String, String)]) -> Result<NpxLaunch> {
    let trimmed = raw_command.trim();
    let explicit_path = Path::new(trimmed);
    let explicit_dir = explicit_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty());

    if explicit_dir.is_some()
        && explicit_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && explicit_path.is_file()
    {
        return Ok(NpxLaunch::DirectExecutable(explicit_path.to_owned()));
    }

    // `node.exe`, `npx.cmd` and the bare `npx` script share a directory, so the
    // shims the search path reaches name the installations worth searching.
    let path_dirs = search_dirs(extra_env);
    let shims = which_all(&path_dirs, "npx");
    let mut install_dirs: Vec<PathBuf> = explicit_dir.map(Path::to_owned).into_iter().collect();
    install_dirs.extend(
        shims
            .iter()
            .filter_map(|shim| shim.parent())
            .map(Path::to_owned),
    );
    let mut node_dirs = install_dirs.clone();
    node_dirs.extend(path_dirs.iter().cloned());
    if let Some(mut node) = which_all(&node_dirs, "node.exe").into_iter().next() {
        let mut candidate_dirs = install_dirs;
        candidate_dirs.extend(node.parent().map(Path::to_owned));
        if find_file_in_dirs(&candidate_dirs, NPX_CLI).is_none()
            && let Some(real_node) =
                run_node_probe(&node, &[OsStr::new("-p"), OsStr::new("process.execPath")]).await
            && real_node.is_file()
        {
            if let Some(dir) = real_node.parent() {
                candidate_dirs.push(dir.to_owned());
            }
            node = real_node;
        }
        let mut cli = None;
        if let Some(prefix_js) =
            find_file_in_dirs(&candidate_dirs, "node_modules/npm/bin/npm-prefix.js")
            && let Some(prefix) = run_node_probe(&node, &[prefix_js.as_os_str()]).await
        {
            cli = Some(prefix.join(NPX_CLI)).filter(|path| path.is_file());
        }
        if let Some(npx_cli_js) = cli
            .or_else(|| find_file_in_dirs(&candidate_dirs, NPX_CLI))
            .or_else(|| {
                effective_env(extra_env, "APPDATA")
                    .map(|dir| Path::new(&dir).join("npm").join(NPX_CLI))
                    .filter(|path| path.is_file())
            })
        {
            return Ok(NpxLaunch::NodeCli {
                node_exe: node,
                npx_cli_js,
            });
        }
    }

    if explicit_dir.is_some()
        && explicit_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
        && explicit_path.is_file()
    {
        return Ok(NpxLaunch::DirectExecutable(explicit_path.to_owned()));
    }
    if let Some(shim) = shims.into_iter().next() {
        return Ok(NpxLaunch::DirectExecutable(shim));
    }
    bail!("`{raw_command}` needs npx-cli.js next to node.exe, or an npx.exe on PATH")
}

#[cfg(windows)]
fn find_file_in_dirs(dirs: &[PathBuf], file_name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(file_name))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
async fn run_node_probe(node_exe: &Path, args: &[&OsStr]) -> Option<PathBuf> {
    let mut command = tokio::process::Command::new(node_exe);
    command.args(args);
    ene_workspace::process::isolate_environment(&mut command);
    let probe = ene_workspace::process::output_bounded(command, 16_384);
    let output = tokio::time::timeout(PROBE_TIMEOUT, probe)
        .await
        .ok()?
        .ok()?;
    if output.truncated || !output.status.success() {
        return None;
    }
    let stdout = output.stdout_text();
    let line = stdout.lines().find(|line| !line.trim().is_empty())?.trim();
    Some(PathBuf::from(line))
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
        let cli_js = node_dir.join(NPX_CLI);
        std::fs::create_dir_all(cli_js.parent().unwrap_or(&node_dir))?;
        std::fs::write(&node_exe, b"")?;
        std::fs::write(&cli_js, b"")?;
        let launch = resolve_launch("npx", &path_env(&[&node_dir])).await?;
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
        let mut env = path_env(&[&empty]);
        env.push((
            "APPDATA".to_owned(),
            root.path()
                .join("no-appdata")
                .to_string_lossy()
                .into_owned(),
        ));
        let error = resolve_launch("npx", &env)
            .await
            .err()
            .map_or_else(String::new, |error| error.to_string());
        assert!(error.contains("npx-cli.js"), "{error}");
        Ok(())
    }

    /// A connection environment that searches only these directories, so a real
    /// npm installation on the machine cannot change the outcome.
    #[cfg(windows)]
    fn path_env(dirs: &[&std::path::Path]) -> Vec<(String, String)> {
        let paths = std::env::join_paths(dirs.iter().map(|dir| dir.to_path_buf()))
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        vec![("PATH".to_owned(), paths)]
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn non_windows_spawns_the_declared_command() -> Result<()> {
        let args = vec!["--yes".to_owned(), "pkg".to_owned()];
        assert_eq!(launch("npx", &args, &[]).await?, ("npx".to_owned(), args));
        Ok(())
    }
}
