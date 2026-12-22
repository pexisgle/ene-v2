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
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::ApiError;

/// Where a running server listens and the key it requires.
///
/// Every copy may be kept for as long as its holder likes - a cached model, a
/// work run still waiting on an approval - and keeps nothing alive: a server is
/// protected only by the [`Lease`] each request in flight holds, so the idle
/// time to live runs between requests, as it does for llama-swap.
#[derive(Clone, Debug)]
pub(crate) struct Endpoint {
    /// `http://127.0.0.1:<port>`; llama.cpp's OpenAI API is under `/v1`.
    pub url: String,
    pub key: Option<String>,
    /// The requests in flight, which only the [`Server`] itself keeps alive: a
    /// copy of an endpoint upgrades nothing and so holds nothing.
    requests: Weak<()>,
}

impl Endpoint {
    /// Holds the server for as long as the lease lives: one request to it, and
    /// the body that answers it.
    pub(crate) fn hold(&self) -> Option<Lease> {
        self.requests.upgrade()
    }

    /// Whether a request to this server is in flight.
    fn leased(&self) -> bool {
        self.requests.strong_count() > 1
    }
}

/// One request in flight to a local server: dropping it ends the hold.
pub(crate) type Lease = Arc<()>;

impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        self.url == other.url && self.key == other.key
    }
}

impl Eq for Endpoint {}

pub(super) struct Launch {
    /// The model the server runs: a catalog id or the operator's own name,
    /// and the key the server is kept under.
    pub id: String,
    pub engine: Engine,
    /// Approximate resident memory while loaded.
    pub memory_mb: u64,
    /// The model's catalog entry.
    pub spec: &'static Spec,
    pub program: PathBuf,
    /// The subcommand that makes a combined executable serve.
    pub subcommand: Option<&'static str>,
    pub files: Vec<PathBuf>,
    pub gpu: bool,
    /// The model stays loaded while its feature is on.
    pub resident: bool,
    /// Memory the on-demand servers on the CPU may hold together; zero for no
    /// limit.
    pub cpu_budget_mb: u64,
    /// Memory the on-demand servers on the GPU may hold together; zero for no
    /// limit.
    pub gpu_budget_mb: u64,
    /// Host memory an interactive chat server keeps its prompt cache in.
    pub cache_ram_mb: u32,
    pub threads: u32,
    /// GPU memory llama.cpp leaves free when it fits the model.
    pub gpu_margin_mb: u64,
}

struct Server {
    id: String,
    engine: Engine,
    memory_mb: u64,
    child: Box<dyn ChildWrapper>,
    endpoint: Endpoint,
    /// The one handle the endpoint's leases are counted beside: a copy of the
    /// endpoint holds the weak one and so keeps nothing alive.
    _serving: Arc<()>,
    last_used: Instant,
    ready: bool,
    gpu: bool,
    resident: bool,
}

/// A running server as the settings page shows it, and as `stop` selects one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub model: String,
    pub engine: Engine,
    pub pid: Option<u32>,
    pub gpu: bool,
    pub resident: bool,
    pub ready: bool,
}

impl Server {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Whether a request to this server is in flight.
    fn leased(&self) -> bool {
        self.endpoint.leased()
    }

    /// What the server looks like from outside, whether or not it is alive.
    fn view(&self) -> Running {
        Running {
            model: self.id.clone(),
            engine: self.engine,
            pid: self.child.id(),
            gpu: self.gpu,
            resident: self.resident,
            ready: self.ready,
        }
    }
}

/// A model load reads gigabytes from disk; a large one on a slow disk takes
/// minutes.
const START_TIMEOUT: Duration = Duration::from_secs(300);

/// How often a starting server is asked whether it is ready. A local engine
/// answers within a few milliseconds of binding its port, so a start costs
/// about this much more than the load itself.
const START_POLL: Duration = Duration::from_millis(50);

pub(super) struct Supervisor {
    http: reqwest::Client,
    servers: Mutex<HashMap<String, Server>>,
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
        let id = launch.id.clone();
        let endpoint = {
            let mut servers = self.servers.lock().await;
            let alive = servers.get_mut(&id).is_some_and(Server::alive);
            if let Some(server) = servers.get_mut(&id).filter(|_| alive) {
                server.last_used = Instant::now();
                if server.ready {
                    return Ok(server.endpoint.clone());
                }
                server.endpoint.clone()
            } else {
                servers.remove(&id);
                if !launch.resident {
                    evict(&mut servers, &launch)?;
                }
                let server = spawn(&launch)?;
                let endpoint = server.endpoint.clone();
                servers.insert(id, server);
                endpoint
            }
        };
        let started = Instant::now();
        loop {
            if self.healthy(launch.engine, &endpoint).await {
                let mut servers = self.servers.lock().await;
                if let Some(server) = servers.get_mut(&launch.id)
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
                    .get_mut(&launch.id)
                    .is_some_and(|server| server.endpoint == endpoint && server.alive());
                if !running || started.elapsed() > START_TIMEOUT {
                    if servers
                        .get(&launch.id)
                        .is_some_and(|server| server.endpoint == endpoint)
                    {
                        servers.remove(&launch.id);
                    }
                    bail!(ApiError(
                        ErrorCode::Unavailable,
                        "local server failed to start; the model may not fit in memory"
                    ));
                }
            }
            tokio::select! {
                () = cancel.cancelled() => bail!(ApiError(ErrorCode::Canceled, "local server start cancelled")),
                () = tokio::time::sleep(START_POLL) => {}
            }
        }
    }

    async fn healthy(&self, engine: Engine, endpoint: &Endpoint) -> bool {
        let path = match engine {
            Engine::Llama | Engine::Speech => "/health",
            Engine::Whisper => "/",
            Engine::Voicevox => "/version",
        };
        self.http
            .get(format!("{}{path}", endpoint.url))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// Stops every server `which` selects.
    pub(super) async fn stop(&self, which: impl Fn(&Running) -> bool) {
        self.servers
            .lock()
            .await
            .retain(|_, server| !which(&server.view()));
    }

    /// Stops servers unused for longer than their kind may idle.
    pub(super) async fn reap(&self, on_demand: Duration, resident: Duration) {
        self.servers.lock().await.retain(|_, server| {
            if server.leased() {
                server.last_used = Instant::now();
            }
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
            .map(|server| server.memory_mb)
            .sum()
    }
}

/// One running server as [`evictions`] weighs it.
struct Occupant {
    id: String,
    memory_mb: u64,
    gpu: bool,
    resident: bool,
    ready: bool,
    leased: bool,
    last_used: Instant,
}

/// Stops the least recently used on-demand servers of `launch`'s placement
/// until its model fits the budget that placement allows.
///
/// A CPU-placed speech model and a GPU-placed chat model draw on two different
/// pools, so one never evicts the other. When the memory does not fit even
/// after every evictable server has gone, the ones left are resident or in
/// use, and the launch is refused rather than overcommitting the machine.
fn evict(servers: &mut HashMap<String, Server>, launch: &Launch) -> Result<()> {
    let budget_mb = if launch.gpu {
        launch.gpu_budget_mb
    } else {
        launch.cpu_budget_mb
    };
    let occupants: Vec<Occupant> = servers
        .values()
        .map(|server| Occupant {
            id: server.id.clone(),
            memory_mb: server.memory_mb,
            gpu: server.gpu,
            resident: server.resident,
            ready: server.ready,
            leased: server.leased(),
            last_used: server.last_used,
        })
        .collect();
    let stopped =
        evictions(&occupants, budget_mb, launch.memory_mb, launch.gpu).ok_or_else(|| {
            anyhow::anyhow!(
                "the model does not fit the memory budget while other models are in use"
            )
        })?;
    for id in stopped {
        servers.remove(&id);
    }
    Ok(())
}

/// The servers to stop, oldest first, so that `needed_mb` fits `budget_mb`
/// beside the on-demand servers already placed on `gpu`; `None` when it cannot
/// be made to fit. Zero is no limit, and a resident or leased server is never
/// stopped.
fn evictions(
    occupants: &[Occupant],
    budget_mb: u64,
    needed_mb: u64,
    gpu: bool,
) -> Option<Vec<String>> {
    if budget_mb == 0 {
        return Some(Vec::new());
    }
    let placed = |occupant: &&Occupant| occupant.gpu == gpu;
    let mut used: u64 = occupants
        .iter()
        .filter(placed)
        .filter(|occupant| !occupant.resident)
        .map(|occupant| occupant.memory_mb)
        .sum();
    let mut candidates: Vec<&Occupant> = occupants
        .iter()
        .filter(placed)
        .filter(|occupant| !occupant.resident && occupant.ready && !occupant.leased)
        .collect();
    candidates.sort_by_key(|occupant| occupant.last_used);
    let mut stopped = Vec::new();
    for occupant in candidates {
        if used + needed_mb <= budget_mb {
            break;
        }
        used = used.saturating_sub(occupant.memory_mb);
        stopped.push(occupant.id.clone());
    }
    (used + needed_mb <= budget_mb).then_some(stopped)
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
    let mut args: Vec<String> = launch.subcommand.iter().map(|s| (*s).to_owned()).collect();
    let mut files = launch.files.iter();
    // VOICEVOX takes no key, so it listens on loopback alone.
    if launch.engine == Engine::Voicevox {
        args.extend([
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port.to_string(),
        ]);
        return args;
    }
    // speech.cpp takes its model as a positional argument after `serve`,
    // spells its thread count in full and takes no key.
    if launch.engine == Engine::Speech {
        args.extend(
            files
                .next()
                .map(|weights| weights.to_string_lossy().into_owned()),
        );
        args.extend([
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            port.to_string(),
            "--threads".into(),
            launch.threads.max(1).to_string(),
            "--device".into(),
            if launch.gpu { "auto" } else { "cpu" }.into(),
        ]);
        return args;
    }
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
    match launch.engine {
        Engine::Llama => llama_arguments(launch, files.next(), key, &mut args),
        Engine::Whisper => whisper_arguments(launch, &mut args),
        // Reached only through the branches above.
        Engine::Speech | Engine::Voicevox => {}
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
    let speech = spec.serves(Use::Speech);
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
    // A 30 s utterance is about 375 audio tokens plus its transcript; anything
    // wider only grows the compute buffers the model holds.
    let context = if embedding {
        spec.context.min(2048)
    } else if speech {
        spec.context.min(1024)
    } else if spec.serves(Use::Chat) && !launch.resident {
        spec.context
    } else {
        spec.context.min(4096)
    };
    args.extend(["-c".into(), context.to_string()]);
    args.extend(["--alias".into(), spec.id.into()]);
    // One request at a time and the weights mapped so the system may reclaim
    // them. A resident model yields the CPU to whatever the person is doing;
    // an interactive one keeps its priority, since a 60 fps avatar must not
    // starve the answer they are waiting for.
    push(
        args,
        &[
            "--prio",
            if launch.resident { "-1" } else { "0" },
            "--poll",
            "0",
            "-np",
            "1",
        ],
    );
    // A prompt cache pays off only where consecutive turns share a prefix: an
    // interactive conversation. Resident models stay about as light as an
    // ordinary application, and an embedding batch or a transcript reuses
    // nothing.
    let cache_ram = if embedding || speech || launch.resident {
        "0".to_owned()
    } else {
        launch.cache_ram_mb.to_string()
    };
    args.extend([
        "--cache-ram".into(),
        cache_ram,
        "--load-mode".into(),
        "mmap".into(),
    ]);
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
    } else if speech {
        // Flash attention shrinks the buffers the audio projector's attention
        // needs, and one batch holds a whole utterance's embeddings, so the
        // server prefills it in far fewer steps.
        push(args, &["-fa", "on", "-b", "1024", "-ub", "1024", "--jinja"]);
    } else {
        push(
            args,
            &["-fa", "on", "--jinja", "-ctk", "q8_0", "-ctv", "q8_0"],
        );
        if spec.reasoning_off {
            push(args, &["-rea", "off"]);
        }
    }
}

fn spawn(launch: &Launch) -> Result<Server> {
    let port = free_port()?;
    let key = (launch.engine == Engine::Llama)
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
    let serving = Arc::new(());
    Ok(Server {
        id: launch.id.clone(),
        engine: launch.engine,
        memory_mb: launch.memory_mb,
        child,
        endpoint: Endpoint {
            url: format!("http://127.0.0.1:{port}"),
            key,
            requests: Arc::downgrade(&serving),
        },
        _serving: serving,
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
        let spec = spec(id).expect("catalog");
        Launch {
            id: spec.id.to_owned(),
            engine: spec.engine,
            memory_mb: spec.memory_mb,
            spec,
            program: PathBuf::from("/opt/llama-server"),
            subcommand: None,
            files: files.iter().map(PathBuf::from).collect(),
            gpu,
            resident,
            cpu_budget_mb: 0,
            gpu_budget_mb: 0,
            cache_ram_mb: 512,
            threads: 2,
            gpu_margin_mb: 4096,
        }
    }

    fn has(args: &[String], expected: &str) -> bool {
        args.join(" ").contains(expected)
    }

    #[test]
    fn voicevox_listens_on_loopback_with_no_key() {
        let args = arguments(&launch("voicevox", &[], false, false), 4200, Some("k"));
        assert_eq!(args, ["--host", "127.0.0.1", "--port", "4200"]);
    }

    #[test]
    fn every_server_listens_on_loopback_and_serves_one_request_at_a_time() {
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
            "--poll 0 -np 1",
            "-fit on --fit-target 4096",
            "-c 8192",
            "--image-max-tokens 280",
        ] {
            assert!(has(&chat, expected), "{expected}: {chat:?}");
        }
        assert!(!has(&chat, "--device none"));
        assert!(!has(&chat, "--embedding"));
    }

    #[test]
    fn an_interactive_chat_keeps_its_priority_flash_attention_and_prompt_cache() {
        let chat = arguments(
            &launch("gemma-4-e4b", &["/m/w.gguf", "/m/p.gguf"], true, false),
            4100,
            Some("k"),
        );
        for expected in [
            "--prio 0",
            "-fa on",
            "--cache-ram 512",
            "-ctk q8_0 -ctv q8_0",
            "-rea off",
        ] {
            assert!(has(&chat, expected), "{expected}: {chat:?}");
        }
        assert!(!has(&chat, "--prio -1"));
    }

    #[test]
    fn a_speech_model_narrows_its_context_and_prefills_a_whole_utterance_at_once() {
        let cpu = arguments(
            &launch("qwen3-asr-0.6b", &["/m/w.gguf", "/m/a.gguf"], false, false),
            4103,
            Some("k"),
        );
        for expected in [
            "--mmproj /m/a.gguf",
            "-c 1024",
            "-fa on -b 1024 -ub 1024",
            "--prio 0",
            "--cache-ram 0",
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
            "--prio -1",
            "--cache-ram 0",
        ] {
            assert!(has(&embedding, expected), "{expected}: {embedding:?}");
        }
        assert!(!has(&embedding, "--jinja"));
        assert!(!has(&embedding, "-fa"));
        let eye = arguments(
            &launch("qwen3.5-0.8b", &["/m/w.gguf", "/m/p.gguf"], false, true),
            4102,
            Some("k"),
        );
        for expected in [
            "--no-mmproj-offload",
            "-rea off",
            "-c 4096",
            "--prio -1",
            "--cache-ram 0",
            "-fa on",
        ] {
            assert!(has(&eye, expected), "{expected}: {eye:?}");
        }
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

    #[test]
    fn speech_takes_its_model_positionally_and_picks_its_device() {
        let mut cpu = launch(
            "parakeet-tdt-ctc-0.6b-ja-dialogue",
            &["/m/p.gguf"],
            false,
            false,
        );
        cpu.subcommand = Some("serve");
        let args = arguments(&cpu, 4105, None);
        for expected in [
            "serve /m/p.gguf --host 127.0.0.1 --port 4105",
            "--threads 2",
            "--device cpu",
        ] {
            assert!(has(&args, expected), "{expected}: {args:?}");
        }
        assert!(!has(&args, " -m "));
        assert!(!args.iter().any(|arg| arg == "--api-key"));
        let mut gpu = launch(
            "parakeet-tdt-ctc-0.6b-ja-dialogue",
            &["/m/p.gguf"],
            true,
            false,
        );
        gpu.subcommand = Some("serve");
        let args = arguments(&gpu, 4106, Some("k"));
        assert!(has(&args, "--device auto"), "{args:?}");
        // speech.cpp authenticates by loopback alone: no key is ever sent.
        assert!(!args.iter().any(|arg| arg == "--api-key"));
        assert!(!has(&args, "--api-key k"));
    }

    fn occupant(
        id: &str,
        memory_mb: u64,
        gpu: bool,
        resident: bool,
        last_used: Instant,
    ) -> Occupant {
        Occupant {
            id: id.into(),
            memory_mb,
            gpu,
            resident,
            ready: true,
            leased: false,
            last_used,
        }
    }

    /// What `evictions` stops for a launch that fits.
    fn stopped(occupants: &[Occupant], budget_mb: u64, needed_mb: u64, gpu: bool) -> Vec<String> {
        evictions(occupants, budget_mb, needed_mb, gpu).expect("the launch fits")
    }

    fn endpoint(url: &str, serving: &Arc<()>) -> Endpoint {
        Endpoint {
            url: url.into(),
            key: None,
            requests: Arc::downgrade(serving),
        }
    }

    /// A server is protected only by a request in flight: a copy of its endpoint,
    /// left in a cached model or a run waiting on an approval, keeps nothing
    /// alive, however long it is kept.
    #[test]
    fn a_copy_of_an_endpoint_keeps_nothing_alive_and_a_lease_does() {
        let serving = Arc::new(());
        let endpoint = endpoint("http://127.0.0.1:4100", &serving);
        let kept = endpoint.clone();
        assert!(!endpoint.leased(), "a copy is no request in flight");
        let lease = endpoint.hold().expect("the server is running");
        assert!(endpoint.leased(), "a held lease is a request in flight");
        drop(lease);
        assert!(!endpoint.leased(), "the request ended");
        drop(kept);
    }

    #[test]
    fn a_launch_that_cannot_fit_the_budget_is_refused() {
        let now = Instant::now();
        let mut held = occupant(
            "gemma-4-e4b",
            6000,
            true,
            false,
            now - Duration::from_secs(600),
        );
        held.leased = true;
        let occupants = [held, occupant("qwen3.5-4b", 3000, true, false, now)];
        // Stopping the idle server leaves 6000 MB in use, so a 4000 MB model
        // does not fit an 8000 MB budget beside it.
        assert!(
            evictions(&occupants, 8000, 4000, true).is_none(),
            "the launch must be refused rather than overcommit the machine"
        );
        // The same launch fits a second later, once that request is over.
        let free = [occupant(
            "gemma-4-e4b",
            6000,
            true,
            false,
            now - Duration::from_secs(600),
        )];
        assert_eq!(stopped(&free, 8000, 4000, true), ["gemma-4-e4b"]);
        // A resident model is never stopped either, and weighs nothing.
        let resident = [occupant("qwen3.5-4b", 4000, true, true, now)];
        assert!(evictions(&resident, 3000, 4000, true).is_none());
        // Zero is no limit at all.
        assert_eq!(stopped(&occupants, 0, 4000, true), [] as [&str; 0]);
    }

    #[test]
    fn a_server_still_in_use_is_never_evicted() {
        let now = Instant::now();
        let mut held = occupant(
            "gemma-4-e4b",
            4000,
            true,
            false,
            now - Duration::from_secs(600),
        );
        held.leased = true;
        let idle = occupant("qwen3.5-4b", 4000, true, false, now);
        assert_eq!(stopped(&[held, idle], 8000, 4000, true), ["qwen3.5-4b"]);
    }

    #[test]
    fn an_on_demand_server_never_evicts_one_on_the_other_placement() {
        let now = Instant::now();
        let occupants = [
            occupant("qwen3.5-4b", 4000, true, false, now),
            occupant("qwen3-embedding-0.6b", 800, true, true, now),
            occupant("qwen3-asr-1.7b", 3000, false, false, now),
            occupant(
                "whisper-small",
                600,
                false,
                false,
                now - Duration::from_secs(60),
            ),
            occupant("embeddinggemma-2", 420, false, true, now),
        ];
        // A CPU-placed speech model weighs only the CPU pool, where the model
        // the person is talking to does not live.
        assert_eq!(
            stopped(&occupants, 4000, 500, false),
            ["whisper-small"],
            "the least recently used CPU model goes first"
        );
        assert_eq!(
            stopped(&occupants, 4000, 1400, false),
            ["whisper-small", "qwen3-asr-1.7b"],
            "no GPU-placed model is ever weighed"
        );
        // A GPU-placed chat model leaves the CPU pool alone entirely.
        assert_eq!(stopped(&occupants, 8000, 4000, true), [] as [&str; 0]);
        assert_eq!(stopped(&occupants, 5000, 4000, true), ["qwen3.5-4b"]);
        // A resident model weighs nothing: the 420 MB one on the CPU pool is not
        // counted here, or the second model would go as well.
        assert_eq!(stopped(&occupants, 4000, 1000, false), ["whisper-small"]);
        // Nothing evictable is left, so a launch that still does not fit is
        // refused rather than overcommitted.
        assert!(evictions(&occupants, 1, 4000, false).is_none());
        assert_eq!(stopped(&occupants, 0, 4000, false), [] as [&str; 0]);
    }
}
