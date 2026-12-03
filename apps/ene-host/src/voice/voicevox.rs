use crate::voice::{Tuning, options::Options};
use anyhow::{Context as _, Result, ensure};
use ene_rpc::Connection;
use serde::Deserialize;
use serde_json::Value;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

/// Where a VOICEVOX-style engine answers its two synthesis calls.
pub(crate) struct Routes {
    pub(crate) query: String,
    pub(crate) synthesis: String,
}

/// Derives the audio-query and synthesis URLs.
///
/// A Sakura AI Engine endpoint speaks VOICEVOX under `/tts/v1`, a local engine
/// answers under the root, and the connection options may override either path.
pub(crate) fn routes(base: &str, sakura: bool, options: &Options) -> Result<Routes> {
    let base = base.trim_end_matches('/');
    let base = if sakura {
        base.trim_end_matches("/v1")
    } else {
        base
    };
    let (default_query, default_synthesis) = if sakura {
        ("/tts/v1/audio_query", "/tts/v1/synthesis")
    } else {
        ("/audio_query", "/synthesis")
    };
    let query = options.path_or(options.audio_query_path.as_ref(), default_query);
    let synthesis = options.path_or(options.synthesis_path.as_ref(), default_synthesis);
    ensure!(valid_path(&query), "invalid VOICEVOX audio query path");
    ensure!(valid_path(&synthesis), "invalid VOICEVOX synthesis path");
    Ok(Routes {
        query: format!("{base}{query}"),
        synthesis: format!("{base}{synthesis}"),
    })
}

/// A configured path stays a path on the engine's own host: a query, fragment,
/// parent segment or whitespace could redirect or split the request.
fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 2048
        && !path.ends_with('/')
        && !path.contains("//")
        && !path.contains(['?', '#', '\\'])
        && path[1..].split('/').all(|segment| {
            segment != "." && segment != ".." && !segment.contains(char::is_whitespace)
        })
}

/// A Sakura AI Engine endpoint speaks VOICEVOX under a versioned prefix.
pub(crate) fn is_sakura_endpoint(endpoint: &str) -> bool {
    url::Url::parse(endpoint).is_ok_and(|url| url.host_str() == Some("api.ai.sakura.ad.jp"))
}

/// Applies the character's tuning to a VOICEVOX audio query.
pub(crate) fn apply_tuning(query: &mut Value, tuning: &Tuning) {
    query["speedScale"] = tuning.speed().into();
    query["pitchScale"] = tuning.pitch().into();
    if let Some(intonation) = tuning.intonation() {
        query["intonationScale"] = intonation.into();
    }
    query["outputStereo"] = false.into();
}

#[derive(Clone)]
pub(crate) struct Engine {
    http: reqwest::Client,
    process: Arc<Mutex<Option<Process>>>,
}

struct Process {
    endpoint: String,
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
}

#[derive(Deserialize)]
struct Speaker {
    name: String,
    styles: Vec<Style>,
}

#[derive(Deserialize)]
struct Style {
    id: u64,
    name: String,
}

impl Engine {
    pub(crate) fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            process: Arc::default(),
        }
    }

    pub(crate) async fn speakers(
        &self,
        connection: &Connection,
        secret: Option<&str>,
    ) -> Result<Vec<String>> {
        let bytes = self.speaker_response(connection, secret).await?;
        let speakers: Vec<Speaker> = serde_json::from_slice(&bytes)?;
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

    async fn speaker_response(
        &self,
        connection: &Connection,
        secret: Option<&str>,
    ) -> Result<bytes::Bytes> {
        let options = Options::parse(connection)?;
        let base = endpoint(connection)?;
        let sakura = connection.adapter == "sakura"
            || is_sakura_endpoint(&base)
            || options.is_sakura_voicevox();
        let url = if sakura {
            format!("{}/tts/v1/speakers", base.trim_end_matches("/v1"))
        } else {
            format!("{base}/speakers")
        };
        let request = || {
            authorize(self.http.get(&url), secret)
                .timeout(Duration::from_secs(2))
                .send()
        };
        match request().await {
            Ok(response) => bounded(response, 2 * 1024 * 1024).await,
            Err(error) if error.is_connect() => {
                self.start_local(&base, &options).await?;
                let response = request().await.map_err(reqwest::Error::without_url)?;
                bounded(response, 2 * 1024 * 1024).await
            }
            Err(error) => Err(error.without_url().into()),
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

    pub(crate) async fn synthesize(
        &self,
        connection: &Connection,
        text: &str,
        voice: &str,
        tuning: &Tuning,
        secret: Option<&str>,
    ) -> Result<(Vec<u8>, u32)> {
        let base = endpoint(connection)?;
        let options = Options::parse(connection)?;
        let sakura = connection.adapter == "sakura"
            || is_sakura_endpoint(&base)
            || options.is_sakura_voicevox();
        let routes = routes(&base, sakura, &options)?;
        let speaker = match voice.split(':').next().unwrap_or("").trim() {
            "" => options.speaker.unwrap_or(3),
            raw => raw
                .parse::<u64>()
                .map_err(|_| crate::error::invalid("VOICEVOX speaker must be a style ID"))?,
        };
        // The audio query carries the spoken text in its query string, so the
        // request URL never reaches a diagnostic.
        let query = || {
            authorize(self.http.post(&routes.query), secret)
                .query(&[("text", text), ("speaker", &speaker.to_string())])
                .timeout(Duration::from_secs(5))
                .send()
        };
        let response = match query().await {
            Err(error) if error.is_connect() => {
                self.start_local(&base, &options).await?;
                query().await.map_err(reqwest::Error::without_url)?
            }
            other => other.map_err(reqwest::Error::without_url)?,
        };
        let mut data: Value = serde_json::from_slice(&bounded(response, 2 * 1024 * 1024).await?)?;
        apply_tuning(&mut data, tuning);
        let response = authorize(self.http.post(&routes.synthesis), secret)
            .query(&[("speaker", speaker)])
            .json(&data)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let audio = bounded(response, 12 * 1024 * 1024).await?;
        tokio::task::spawn_blocking(move || ene_rpc::pcm::decode_wav(&audio))
            .await
            .map_err(|_| anyhow::anyhow!("audio decoding task failed"))?
    }
}

fn authorize(request: reqwest::RequestBuilder, secret: Option<&str>) -> reqwest::RequestBuilder {
    match secret {
        Some(secret) => request.bearer_auth(secret),
        None => request,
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

async fn bounded(response: reqwest::Response, max: usize) -> Result<bytes::Bytes> {
    let response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    crate::model::bounded_body(response, max).await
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
    use ene_rpc as w;
    use serde_json::json;

    fn options(raw: &str) -> Options {
        Options::parse(&Connection {
            options_json: raw.into(),
            ..Default::default()
        })
        .expect("the options parse")
    }

    /// A query keeps its scales as 32-bit numbers; compare them as such.
    fn scale(query: &Value, key: &str) -> f32 {
        query[key].as_f64().unwrap_or_default() as f32
    }

    #[test]
    fn sakura_voicevox_routes_below_the_versioned_prefix() -> Result<()> {
        let routes = routes("https://api.ai.sakura.ad.jp/v1", true, &options(""))?;
        assert_eq!(
            routes.query,
            "https://api.ai.sakura.ad.jp/tts/v1/audio_query"
        );
        assert_eq!(
            routes.synthesis,
            "https://api.ai.sakura.ad.jp/tts/v1/synthesis"
        );
        assert!(is_sakura_endpoint("https://api.ai.sakura.ad.jp/v1"));
        assert!(!is_sakura_endpoint("http://127.0.0.1:50021"));
        Ok(())
    }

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
    fn a_local_engine_keeps_the_root_paths() -> Result<()> {
        let routes = routes("http://127.0.0.1:50021/", false, &options(""))?;
        assert_eq!(routes.query, "http://127.0.0.1:50021/audio_query");
        assert_eq!(routes.synthesis, "http://127.0.0.1:50021/synthesis");
        Ok(())
    }

    #[test]
    fn the_options_may_override_either_path() -> Result<()> {
        let custom = options(r#"{"audio_query_path":"q","synthesis_path":"/s"}"#);
        let routes = routes("http://engine.test", false, &custom)?;
        assert_eq!(routes.query, "http://engine.test/q");
        assert_eq!(routes.synthesis, "http://engine.test/s");
        Ok(())
    }

    #[test]
    fn a_configured_path_cannot_leave_the_engine_host() {
        for raw in [
            r#"{"synthesis_path":"?x=1"}"#,
            r#"{"synthesis_path":"/s?x=1"}"#,
            r#"{"synthesis_path":"/s#fragment"}"#,
            r#"{"synthesis_path":"/../other"}"#,
            r#"{"synthesis_path":"/a//b"}"#,
            r#"{"synthesis_path":"/a b"}"#,
            r#"{"synthesis_path":"/s/"}"#,
            r#"{"audio_query_path":"https://other.test/q"}"#,
        ] {
            assert!(
                routes("http://engine.test", false, &options(raw)).is_err(),
                "{raw} must be refused"
            );
        }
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

    #[test]
    fn tuning_mutates_the_audio_query() {
        let mut query = json!({"speedScale": 1.0, "pitchScale": -0.05});
        apply_tuning(&mut query, &Tuning::default().with_speed(1.4));
        assert_eq!(scale(&query, "speedScale"), 1.4);
        assert_eq!(scale(&query, "pitchScale"), 0.0);
        assert_eq!(query["outputStereo"], false);
        assert!(query.get("intonationScale").is_none());
    }

    #[test]
    fn the_character_tuning_reaches_speed_pitch_and_style() {
        let character = w::VoiceTuning {
            speed: 0.8,
            pitch: 0.4,
            style: "1.2".into(),
            ..Default::default()
        };
        let tuning = Tuning::from_character(Some(&character));
        let mut query = json!({});
        apply_tuning(&mut query, &tuning);
        assert_eq!(scale(&query, "speedScale"), 0.8);
        // The pitch is clamped to what an engine can render.
        assert_eq!(scale(&query, "pitchScale"), 0.15);
        assert_eq!(scale(&query, "intonationScale"), 1.2);
    }
}
