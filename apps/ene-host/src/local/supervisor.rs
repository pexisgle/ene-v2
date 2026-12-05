//! One local server per model: started on demand, kept while used, stopped
//! when idle or when memory is needed for another.
use super::catalog::{Engine, Spec, Use};
use anyhow::{Result, bail};
use connectrpc::ErrorCode;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::ApiError;

/// Where a running server listens and the key it requires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    /// `http://127.0.0.1:<port>`; llama.cpp's OpenAI API is under `/v1`.
    pub url: String,
    pub key: Option<String>,
}

pub(super) struct Launch {
    pub spec: &'static Spec,
    pub program: PathBuf,
    pub files: Vec<PathBuf>,
    pub gpu: bool,
    /// Memory the running servers may hold together; zero for no limit.
    pub budget_mb: u64,
}

struct Server {
    spec: &'static Spec,
    child: Box<dyn ChildWrapper>,
    endpoint: Endpoint,
    last_used: Instant,
    ready: bool,
}

impl Server {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

/// A model load reads gigabytes from disk; a large one on a slow disk takes
/// minutes.
const START_TIMEOUT: Duration = Duration::from_secs(300);

pub(super) struct Supervisor {
    http: reqwest::Client,
    servers: Mutex<HashMap<&'static str, Server>>,
}

impl Supervisor {
    pub(super) fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            servers: Mutex::default(),
        }
    }

    pub(super) async fn ensure(
        &self,
        launch: Launch,
        cancel: &CancellationToken,
    ) -> Result<Endpoint> {
        let id = launch.spec.id;
        let endpoint = {
            let mut servers = self.servers.lock().await;
            let alive = servers.get_mut(id).is_some_and(Server::alive);
            if let Some(server) = servers.get_mut(id).filter(|_| alive) {
                server.last_used = Instant::now();
                if server.ready {
                    return Ok(server.endpoint.clone());
                }
                server.endpoint.clone()
            } else {
                servers.remove(id);
                evict(&mut servers, launch.budget_mb, launch.spec.memory_mb);
                let server = spawn(&launch)?;
                let endpoint = server.endpoint.clone();
                servers.insert(id, server);
                endpoint
            }
        };
        let started = Instant::now();
        loop {
            if self.healthy(launch.spec.engine, &endpoint).await {
                let mut servers = self.servers.lock().await;
                if let Some(server) = servers.get_mut(id)
                    && server.endpoint == endpoint
                {
                    server.ready = true;
                    server.last_used = Instant::now();
                    return Ok(endpoint);
                }
                bail!(ApiError(ErrorCode::Unavailable, "local server stopped"));
            }
            {
                let mut servers = self.servers.lock().await;
                let running = servers
                    .get_mut(id)
                    .is_some_and(|server| server.endpoint == endpoint && server.alive());
                if !running || started.elapsed() > START_TIMEOUT {
                    if servers
                        .get(id)
                        .is_some_and(|server| server.endpoint == endpoint)
                    {
                        servers.remove(id);
                    }
                    bail!(ApiError(
                        ErrorCode::Unavailable,
                        "local server failed to start; the model may not fit in memory"
                    ));
                }
            }
            tokio::select! {
                () = cancel.cancelled() => bail!(ApiError(ErrorCode::Canceled, "local server start cancelled")),
                () = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
        }
    }

    async fn healthy(&self, engine: Engine, endpoint: &Endpoint) -> bool {
        let path = match engine {
            Engine::Llama => "/health",
            Engine::Whisper => "/",
        };
        self.http
            .get(format!("{}{path}", endpoint.url))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// Stops every server whose model `which` selects.
    pub(super) async fn stop(&self, which: impl Fn(&Spec) -> bool) {
        self.servers
            .lock()
            .await
            .retain(|_, server| !which(server.spec));
    }

    pub(super) async fn reap(&self, idle: Duration) {
        self.servers.lock().await.retain(|_, server| {
            server.alive() && (!server.ready || server.last_used.elapsed() < idle)
        });
    }
}

/// Stops the least recently used servers until `needed` fits the budget.
fn evict(servers: &mut HashMap<&'static str, Server>, budget_mb: u64, needed: u64) {
    if budget_mb == 0 {
        return;
    }
    loop {
        let used: u64 = servers.values().map(|server| server.spec.memory_mb).sum();
        if used + needed <= budget_mb {
            return;
        }
        let Some(oldest) = servers
            .iter()
            .filter(|(_, server)| server.ready)
            .min_by_key(|(_, server)| server.last_used)
            .map(|(id, _)| *id)
        else {
            return;
        };
        servers.remove(oldest);
    }
}

fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// The arguments that start `launch`'s server on `port`.
pub(super) fn arguments(launch: &Launch, port: u16, key: Option<&str>) -> Vec<String> {
    let spec = launch.spec;
    let mut args: Vec<String> = Vec::new();
    let mut files = launch.files.iter();
    if let Some(weights) = files.next() {
        args.extend(["-m".into(), weights.to_string_lossy().into_owned()]);
    }
    args.extend([
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
    ]);
    match spec.engine {
        Engine::Llama => {
            if let Some(projector) = files.next() {
                args.extend(["--mmproj".into(), projector.to_string_lossy().into_owned()]);
            }
            if let Some(key) = key {
                args.extend(["--api-key".into(), key.to_owned()]);
            }
            args.extend([
                "-c".into(),
                spec.context.to_string(),
                "-ngl".into(),
                if launch.gpu { "999" } else { "0" }.into(),
                "--alias".into(),
                spec.id.into(),
            ]);
            if spec.serves(Use::Embedding) {
                args.push("--embeddings".into());
            }
            if spec.serves(Use::Chat) || spec.serves(Use::Vision) {
                args.push("--jinja".into());
            }
        }
        Engine::Whisper => args.extend(["-l".into(), "auto".into()]),
    }
    args
}

fn spawn(launch: &Launch) -> Result<Server> {
    let port = free_port()?;
    let key = (launch.spec.engine == Engine::Llama)
        .then(|| {
            let mut bytes = [0_u8; 24];
            getrandom::fill(&mut bytes).map(|()| hex::encode(bytes))
        })
        .transpose()
        .map_err(|_| anyhow::anyhow!("random key unavailable"))?;
    let args = arguments(launch, port, key.as_deref());
    let program = launch.program.clone();
    let mut command = CommandWrap::with_new(&program, |command| {
        ene_workspace::process::isolate_environment(command);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(dir) = program.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            command.current_dir(dir);
            // The prebuilt servers load their backends from their own folder.
            #[cfg(target_os = "linux")]
            command.env("LD_LIBRARY_PATH", dir);
            #[cfg(target_os = "macos")]
            command.env("DYLD_LIBRARY_PATH", dir);
        }
    });
    ene_workspace::process::contain(&mut command);
    let child = command.spawn().map_err(|_| {
        ApiError(
            ErrorCode::FailedPrecondition,
            "the local server could not be started",
        )
    })?;
    Ok(Server {
        spec: launch.spec,
        child,
        endpoint: Endpoint {
            url: format!("http://127.0.0.1:{port}"),
            key,
        },
        last_used: Instant::now(),
        ready: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::catalog::spec;

    fn launch(id: &str, files: &[&str]) -> Launch {
        Launch {
            spec: spec(id).expect("catalog"),
            program: PathBuf::from("/opt/llama-server"),
            files: files.iter().map(PathBuf::from).collect(),
            gpu: true,
            budget_mb: 0,
        }
    }

    #[test]
    fn servers_listen_on_loopback_with_their_key_and_role_flags() {
        let vision = arguments(
            &launch("gemma-3-4b", &["/m/w.gguf", "/m/p.gguf"]),
            4100,
            Some("k"),
        );
        let joined = vision.join(" ");
        assert!(joined.contains("-m /m/w.gguf"));
        assert!(joined.contains("--mmproj /m/p.gguf"));
        assert!(joined.contains("--host 127.0.0.1 --port 4100"));
        assert!(joined.contains("--api-key k"));
        assert!(joined.contains("-ngl 999"));
        assert!(!joined.contains("--embeddings"));
        let embedding = arguments(
            &launch("embeddinggemma-300m", &["/m/e.gguf"]),
            4101,
            Some("k"),
        );
        assert!(embedding.contains(&"--embeddings".to_owned()));
        let whisper = arguments(&launch("whisper-small", &["/m/s.bin"]), 4102, None);
        assert!(!whisper.iter().any(|arg| arg == "--api-key"));
        assert!(whisper.join(" ").contains("-l auto"));
    }
}
