//! Starts the operator's local VOICEVOX engine before the VOICEVOX plugin
//! speaks to it.
use crate::voice::options::Options;
use anyhow::{Context as _, Result, ensure};
use ene_rpc::Connection;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

#[derive(Clone)]
pub(crate) struct Engine {
    http: reqwest::Client,
    process: Arc<Mutex<Option<Process>>>,
}

struct Process {
    endpoint: String,
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
}

impl Engine {
    pub(crate) fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            process: Arc::default(),
        }
    }

    /// Ensures the operator's local engine is ready before handing its URL to a guest.
    pub(crate) async fn ensure_local(&self, connection: &Connection) -> Result<()> {
        let base = endpoint(connection)?;
        let url = crate::model::check_endpoint(&base)?;
        if url.scheme() != "http"
            || !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        {
            return Ok(());
        }
        // Any HTTP response means a service is listening. Compatibility engines need
        // only implement the synthesis endpoints.
        match self
            .http
            .get(format!("{base}/version"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_connect() => {
                self.start_local(&base, &Options::parse(connection)?).await
            }
            Err(error) => Err(error.without_url().into()),
        }
    }

    async fn start_local(&self, base: &str, options: &Options) -> Result<()> {
        use process_wrap::tokio::CommandWrap;

        let url = crate::model::check_endpoint(base)?;
        ensure!(
            url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            "only a loopback VOICEVOX engine can be started locally"
        );
        let mut process = self.process.lock().await;
        let version = format!("{base}/version");
        if self
            .http
            .get(&version)
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .is_ok_and(|reply| reply.status().is_success())
        {
            return Ok(());
        }
        if process.as_mut().is_none_or(|process| {
            process.endpoint != base || !matches!(process.child.try_wait(), Ok(None))
        }) {
            let program = engine_path(options.engine_path.clone())?
                .ok_or_else(|| crate::error::missing("VOICEVOX engine not installed"))?;
            let port = url
                .port_or_known_default()
                .context("missing HTTP port")?
                .to_string();
            let host = url
                .host_str()
                .unwrap_or("127.0.0.1")
                .trim_matches(['[', ']']);
            let mut command = CommandWrap::with_new(&program, |command| {
                command
                    .args(["--host", host, "--port", &port])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(parent) = program.parent().filter(|path| !path.as_os_str().is_empty()) {
                    command.current_dir(parent);
                }
            });
            ene_workspace::process::contain(&mut command);
            *process = Some(Process {
                endpoint: base.to_owned(),
                child: command.spawn()?,
            });
        }
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                if self
                    .http
                    .get(&version)
                    .timeout(Duration::from_secs(1))
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success())
                {
                    return Ok(());
                }
                ensure!(
                    process
                        .as_mut()
                        .is_some_and(|process| matches!(process.child.try_wait(), Ok(None))),
                    "VOICEVOX engine exited"
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await?
    }
}

fn endpoint(connection: &Connection) -> Result<String> {
    let mut url = crate::model::check_endpoint(&connection.endpoint)?;
    if url.port().is_none()
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        && !connection
            .endpoint
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .is_some_and(|authority| authority.ends_with(":80"))
    {
        url.set_port(Some(50021))
            .map_err(|()| crate::error::invalid("invalid VOICEVOX port"))?;
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// An operator-supplied engine is only honoured as an absolute file path
/// without indirection, so a relative, directory or parent segment cannot
/// redirect the spawn to something else.
fn valid_engine_path(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
        && path.is_file()
}

/// Resolves the engine program to spawn.
///
/// A path the operator supplied, through the connection options or an
/// environment variable, must name an existing absolute file: a stale entry is
/// reported instead of silently spawning an engine the operator did not pick.
fn engine_path(explicit: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let configured = explicit.into_iter().chain(
        ["ENE_VOICEVOX_ENGINE", "VOICEVOX_ENGINE_PATH"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from),
    );
    let mut paths = Vec::new();
    for path in configured {
        ensure!(
            valid_engine_path(&path),
            "a configured VOICEVOX engine is not an absolute file"
        );
        paths.push(path);
    }
    #[cfg(windows)]
    for dir in ["LOCALAPPDATA", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
    {
        let dir = PathBuf::from(dir);
        paths.push(dir.join("Programs/VOICEVOX/vv-engine/run.exe"));
        paths.push(dir.join("VOICEVOX/vv-engine/run.exe"));
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let root = PathBuf::from(local).join("Microsoft/WinGet/Packages");
        if let Ok(entries) = std::fs::read_dir(root) {
            let mut installed: Vec<_> = entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("HiroshibaKazuyuki.VOICEVOX")
                })
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().contains(".CPU"),
                        entry.path().join("VOICEVOX/vv-engine/run.exe"),
                    )
                })
                .collect();
            installed.sort_unstable_by(|left, right| right.cmp(left));
            paths.extend(installed.into_iter().map(|(_, path)| path));
        }
    }
    #[cfg(not(windows))]
    paths.extend(
        [
            "/opt/voicevox/vv-engine/run",
            "/usr/local/bin/voicevox_engine",
            "/Applications/VOICEVOX.app/Contents/Resources/vv-engine/run",
        ]
        .map(PathBuf::from),
    );
    #[cfg(not(windows))]
    if let Some(dirs) = directories::BaseDirs::new() {
        paths.push(
            dirs.home_dir()
                .join("Applications/VOICEVOX.app/Contents/Resources/vv-engine/run"),
        );
        paths.push(dirs.home_dir().join("voicevox/vv-engine/run"));
        paths.push(dirs.data_local_dir().join("VOICEVOX/vv-engine/run"));
        paths.push(dirs.data_local_dir().join("voicevox/vv-engine/run"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path).map(|dir| {
            dir.join(if cfg!(windows) {
                "voicevox_engine.exe"
            } else {
                "voicevox_engine"
            })
        }));
    }
    Ok(paths.into_iter().find(|path| path.is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_engine_uses_the_effective_http_port() -> Result<()> {
        for (address, port) in [
            ("http://localhost", 50021),
            ("http://localhost:80", 80),
            ("http://localhost:10000", 10000),
        ] {
            let base = endpoint(&Connection {
                endpoint: address.into(),
                ..Default::default()
            })?;
            assert_eq!(url::Url::parse(&base)?.port_or_known_default(), Some(port));
        }
        Ok(())
    }

    #[test]
    fn only_an_absolute_file_names_the_engine() -> Result<()> {
        assert!(valid_engine_path(&std::env::current_exe()?));
        assert!(!valid_engine_path(Path::new("run.exe")));
        assert!(!valid_engine_path(
            &std::env::current_exe()?.with_file_name("missing-run")
        ));
        assert!(!valid_engine_path(
            &std::env::current_exe()?.join("../missing-run")
        ));
        Ok(())
    }
}
