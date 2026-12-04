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
use url::Url;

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
        let url = endpoint(connection)?;
        if !loopback_http(&url) {
            return Ok(());
        }
        let base = url.as_str().trim_end_matches('/');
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
                self.start_local(&url, base, &Options::parse(connection)?)
                    .await
            }
            Err(error) => Err(error.without_url().into()),
        }
    }

    /// Starts the engine for `url`, a loopback HTTP endpoint whose text is `base`.
    async fn start_local(&self, url: &Url, base: &str, options: &Options) -> Result<()> {
        use process_wrap::tokio::CommandWrap;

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

fn loopback_http(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn endpoint(connection: &Connection) -> Result<Url> {
    let mut url = crate::model::check_endpoint(&connection.endpoint)?;
    if url.port().is_none()
        && loopback_http(&url)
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
    Ok(url)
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

/// Sends one request through the connection's client and reads the whole body.
async fn exchange(
    model: &crate::model::Model,
    request: http::Request<bytes::Bytes>,
) -> Result<Vec<u8>> {
    use rig_core::http_client::HttpClientExt as _;
    let response = model
        .http
        .send_streaming(request)
        .await
        .map_err(|_| anyhow::anyhow!("the speech engine is unreachable"))?;
    ensure!(
        response.status().is_success(),
        "the speech engine refused the request: {}",
        response.status()
    );
    crate::model::read_stream(response, super::synthesis::MAX_AUDIO).await
}

/// The engine's speaker styles, as `id:speaker（style）`.
pub(crate) async fn voices(model: &crate::model::Model) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Speaker {
        name: String,
        styles: Vec<Style>,
    }
    #[derive(serde::Deserialize)]
    struct Style {
        id: u64,
        name: String,
    }
    let request =
        http::Request::get(format!("{}/speakers", model.endpoint)).body(bytes::Bytes::new())?;
    let speakers: Vec<Speaker> = serde_json::from_slice(&exchange(model, request).await?)?;
    Ok(speakers
        .into_iter()
        .flat_map(|speaker| {
            speaker
                .styles
                .into_iter()
                .map(move |style| format!("{}:{}（{}）", style.id, speaker.name, style.name))
        })
        .collect())
}

/// One sentence as 16-bit mono PCM and its rate. The voice, or else the
/// model, names the style by its leading number.
pub(crate) async fn synthesize(
    model: &crate::model::Model,
    text: &str,
    voice: &str,
    tuning: &super::Tuning,
) -> Result<(Vec<u8>, u32)> {
    let chosen = if voice.trim().is_empty() {
        &model.selection.model
    } else {
        voice
    };
    let speaker: u64 = match chosen.split(':').next().unwrap_or("").trim() {
        "" => 3,
        id => id.parse().context("invalid VOICEVOX style")?,
    };
    let query = form_urlencoded_query(speaker, text);
    let request = http::Request::post(format!("{}/audio_query?{query}", model.endpoint))
        .body(bytes::Bytes::new())?;
    let mut query: serde_json::Value = serde_json::from_slice(&exchange(model, request).await?)?;
    let fields = query
        .as_object_mut()
        .context("invalid VOICEVOX audio query")?;
    fields.insert("speedScale".into(), tuning.speed.into());
    fields.insert("pitchScale".into(), tuning.pitch.into());
    fields.insert("outputStereo".into(), false.into());
    if let Ok(value) = tuning.style.parse::<f32>()
        && value.is_finite()
    {
        fields.insert("intonationScale".into(), value.clamp(0., 2.).into());
    }
    let request = http::Request::post(format!("{}/synthesis?speaker={speaker}", model.endpoint))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(bytes::Bytes::from(serde_json::to_vec(&query)?))?;
    let wav = exchange(model, request).await?;
    tokio::task::spawn_blocking(move || ene_rpc::pcm::decode_wav(&wav)).await?
}

fn form_urlencoded_query(speaker: u64, text: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("speaker", &speaker.to_string())
        .append_pair("text", text)
        .finish()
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
            let url = endpoint(&Connection {
                endpoint: address.into(),
                ..Default::default()
            })?;
            assert_eq!(url.port_or_known_default(), Some(port));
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
