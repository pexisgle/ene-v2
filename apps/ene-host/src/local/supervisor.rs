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
    /// The subcommand that makes a combined executable serve.
    pub subcommand: Option<&'static str>,
    pub files: Vec<PathBuf>,
    pub gpu: bool,
    /// The model stays loaded while its feature is on.
    pub resident: bool,
    /// Memory the on-demand servers may hold together; zero for no limit.
    pub budget_mb: u64,
    pub threads: u32,
    /// GPU memory llama.cpp leaves free when it fits the model.
    pub gpu_margin_mb: u64,
}

struct Server {
    spec: &'static Spec,
    child: Box<dyn ChildWrapper>,
    endpoint: Endpoint,
    last_used: Instant,
    ready: bool,
    gpu: bool,
    resident: bool,
}

/// A running server as the settings page shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub model: &'static str,
    pub pid: Option<u32>,
    pub gpu: bool,
    pub resident: bool,
    pub ready: bool,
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
                if !launch.resident {
                    evict(&mut servers, launch.budget_mb, launch.spec.memory_mb);
                }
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

    /// Stops servers unused for longer than their kind may idle.
    pub(super) async fn reap(&self, on_demand: Duration, resident: Duration) {
        self.servers.lock().await.retain(|_, server| {
            let idle = if server.resident { resident } else { on_demand };
            server.alive() && (!server.ready || server.last_used.elapsed() < idle)
        });
    }

    /// Whether `id`'s server is running.
    pub(super) async fn running(&self, id: &str) -> bool {
        self.servers
            .lock()
            .await
            .get_mut(id)
            .is_some_and(Server::alive)
    }

    /// Memory the on-demand servers hold, which a new one may reclaim.
    pub(super) async fn on_demand_mb(&self) -> u64 {
        self.servers
            .lock()
            .await
            .values()
            .filter(|server| !server.resident && server.ready)
            .map(|server| server.spec.memory_mb)
            .sum()
    }

    pub(super) async fn list(&self) -> Vec<Running> {
        let mut servers = self.servers.lock().await;
        let mut list: Vec<Running> = servers
            .values_mut()
            .filter_map(|server| {
                server.alive().then(|| Running {
                    model: server.spec.id,
                    pid: server.child.id(),
                    gpu: server.gpu,
                    resident: server.resident,
                    ready: server.ready,
                })
            })
            .collect();
        list.sort_by_key(|running| running.model);
        list
    }
}

/// Stops the least recently used on-demand servers until `needed` fits the
/// budget.
fn evict(servers: &mut HashMap<&'static str, Server>, budget_mb: u64, needed: u64) {
    if budget_mb == 0 {
        return;
    }
    loop {
        let used: u64 = servers
            .values()
            .filter(|server| !server.resident)
            .map(|server| server.spec.memory_mb)
            .sum();
        if used + needed <= budget_mb {
            return;
        }
        let Some(oldest) = servers
            .iter()
            .filter(|(_, server)| server.ready && !server.resident)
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

/// Images the eye sends are described at this many tokens at most, which
/// bounds the compute and memory one frame takes.
const IMAGE_MAX_TOKENS: u32 = 280;

/// The arguments that start `launch`'s server on `port`. Every server runs at
/// low priority without busy-waiting, so the desktop stays responsive.
pub(super) fn arguments(launch: &Launch, port: u16, key: Option<&str>) -> Vec<String> {
    let spec = launch.spec;
    let mut args: Vec<String> = launch.subcommand.iter().map(|s| (*s).to_owned()).collect();
    let mut files = launch.files.iter();
    if let Some(weights) = files.next() {
        args.extend(["-m".into(), weights.to_string_lossy().into_owned()]);
    }
    args.extend([
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "-t".into(),
        launch.threads.max(1).to_string(),
    ]);
    match spec.engine {
        Engine::Llama => llama_arguments(launch, files.next(), key, &mut args),
        Engine::Whisper => whisper_arguments(launch, &mut args),
    }
    args
}

/// whisper-server keeps one decoder (greedy decoding instead of best of two)
/// and uses flash attention, which shrinks the compute buffers that make up
/// most of its memory beyond the weights. A CUDA build stays off the GPU
/// unless the budget placed the model there.
fn whisper_arguments(launch: &Launch, args: &mut Vec<String>) {
    args.extend(["-l", "auto", "-bo", "1", "-fa"].map(String::from));
    if !launch.gpu {
        args.push("-ng".into());
    }
}

fn llama_arguments(
    launch: &Launch,
    projector: Option<&PathBuf>,
    key: Option<&str>,
    args: &mut Vec<String>,
) {
    let spec = launch.spec;
    let embedding = spec.serves(Use::Embedding);
    let push = |args: &mut Vec<String>, items: &[&str]| {
        args.extend(items.iter().map(|item| (*item).to_owned()));
    };
    if let Some(projector) = projector {
        args.extend(["--mmproj".into(), projector.to_string_lossy().into_owned()]);
        if spec.serves(Use::Vision) {
            args.extend(["--image-max-tokens".into(), IMAGE_MAX_TOKENS.to_string()]);
        }
    }
    if let Some(key) = key {
        args.extend(["--api-key".into(), key.to_owned()]);
    }
    let context = if embedding {
        spec.context.min(2048)
    } else if spec.serves(Use::Chat) && !launch.resident {
        spec.context
    } else {
        spec.context.min(4096)
    };
    args.extend([
        "-c".into(),
        context.to_string(),
        "--alias".into(),
        spec.id.into(),
    ]);
    // One request at a time, no prompt cache kept in RAM, and the weights
    // mapped so the system may reclaim them.
    push(
        args,
        &[
            "--prio",
            "-1",
            "--poll",
            "0",
            "-np",
            "1",
            "--cache-ram",
            "0",
            "--load-mode",
            "mmap",
        ],
    );
    if launch.gpu {
        args.extend([
            "-fit".into(),
            "on".into(),
            "--fit-target".into(),
            launch.gpu_margin_mb.max(1024).to_string(),
        ]);
    } else {
        push(args, &["--device", "none", "-ngl", "0"]);
        if projector.is_some() {
            args.push("--no-mmproj-offload".into());
        }
    }
    if embedding {
        // A batch holds whole inputs, which never exceed the context.
        let batch = context.to_string();
        args.extend([
            "--embedding".into(),
            "-b".into(),
            batch.clone(),
            "-ub".into(),
            batch,
        ]);
    } else if spec.serves(Use::Speech) {
        // A transcript is short; full-precision attention keeps it faithful.
        args.push("--jinja".into());
    } else {
        push(args, &["--jinja", "-ctk", "q8_0", "-ctv", "q8_0"]);
        if spec.reasoning_off {
            push(args, &["-rea", "off"]);
        }
    }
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
            command.env("LD_LIBRARY_PATH", super::hardware::library_path(dir));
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
        gpu: launch.gpu,
        resident: launch.resident,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::catalog::spec;

    fn launch(id: &str, files: &[&str], gpu: bool, resident: bool) -> Launch {
        Launch {
            spec: spec(id).expect("catalog"),
            program: PathBuf::from("/opt/llama-server"),
            subcommand: None,
            files: files.iter().map(PathBuf::from).collect(),
            gpu,
            resident,
            budget_mb: 0,
            threads: 2,
            gpu_margin_mb: 4096,
        }
    }

    fn has(args: &[String], expected: &str) -> bool {
        args.join(" ").contains(expected)
    }

    #[test]
    fn every_server_listens_on_loopback_at_low_priority() {
        let chat = arguments(
            &launch("gemma-4-e4b", &["/m/w.gguf", "/m/p.gguf"], true, false),
            4100,
            Some("k"),
        );
        for expected in [
            "-m /m/w.gguf",
            "--mmproj /m/p.gguf",
            "--host 127.0.0.1 --port 4100",
            "--api-key k",
            "--prio -1 --poll 0 -np 1 --cache-ram 0",
            "-fit on --fit-target 4096",
            "-c 8192",
            "-ctk q8_0 -ctv q8_0",
            "--image-max-tokens 280",
        ] {
            assert!(has(&chat, expected), "{expected}: {chat:?}");
        }
        assert!(!has(&chat, "--device none"));
        assert!(!has(&chat, "--embedding"));
        assert!(!has(&chat, "-rea off"));
    }

    #[test]
    fn a_speech_model_in_llama_cpp_hears_through_its_projector() {
        let cpu = arguments(
            &launch("qwen3-asr-0.6b", &["/m/w.gguf", "/m/a.gguf"], false, false),
            4103,
            Some("k"),
        );
        for expected in [
            "--mmproj /m/a.gguf",
            "-c 4096",
            "--prio -1",
            "--device none -ngl 0 --no-mmproj-offload",
            "--jinja",
        ] {
            assert!(has(&cpu, expected), "{expected}: {cpu:?}");
        }
        assert!(!has(&cpu, "--image-max-tokens"));
        assert!(!has(&cpu, "-ctk"));
        assert!(!has(&cpu, "--embedding"));
    }

    #[test]
    fn whisper_decodes_greedily_and_stays_off_the_gpu_unless_placed_there() {
        let cpu = arguments(
            &launch("whisper-small", &["/m/s.bin"], false, false),
            4102,
            None,
        );
        for expected in ["-m /m/s.bin", "-l auto -bo 1 -fa", "-ng", "-t 2"] {
            assert!(has(&cpu, expected), "{expected}: {cpu:?}");
        }
        assert!(!has(&cpu, "--prio"));
        let gpu = arguments(
            &launch("whisper-small", &["/m/s.bin"], true, false),
            4102,
            None,
        );
        assert!(!gpu.iter().any(|arg| arg == "-ng"), "{gpu:?}");
    }

    #[test]
    fn a_resident_embedding_model_stays_small_and_off_the_gpu() {
        let embedding = arguments(
            &launch("embeddinggemma-2", &["/m/e.gguf"], false, true),
            4101,
            Some("k"),
        );
        for expected in [
            "--device none -ngl 0",
            "--embedding -b 2048 -ub 2048",
            "-c 2048",
            "-t 2",
        ] {
            assert!(has(&embedding, expected), "{expected}: {embedding:?}");
        }
        assert!(!has(&embedding, "--jinja"));
        let eye = arguments(
            &launch("qwen3.5-0.8b", &["/m/w.gguf", "/m/p.gguf"], false, true),
            4102,
            Some("k"),
        );
        assert!(has(&eye, "--no-mmproj-offload"));
        assert!(has(&eye, "-rea off"));
        assert!(has(&eye, "-c 4096"));
    }

    #[test]
    fn a_combined_executable_serves_through_its_subcommand() {
        let mut combined = launch("embeddinggemma-2", &["/m/e.gguf"], false, true);
        combined.subcommand = Some("serve");
        assert_eq!(arguments(&combined, 4103, None)[0], "serve");
        let whisper = arguments(
            &launch("whisper-small", &["/m/s.bin"], false, false),
            4104,
            None,
        );
        assert!(!whisper.iter().any(|arg| arg == "--api-key"));
        assert!(has(&whisper, "-l auto"));
    }
}
