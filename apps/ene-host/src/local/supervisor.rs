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

/// A model outside the catalog that the operator named directly: a
/// `speech:`/`llama:`/`whisper:` prefix or a bare weights path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CustomModel {
    pub engine: Engine,
    /// The argument the server takes for the model: a path, or a model spec
    /// speech.cpp resolves itself.
    pub arg: String,
    /// The file on disk when the argument names one.
    pub local_file: Option<PathBuf>,
}

/// Resolves an operator-supplied model. An argument is refused when it is
/// empty or starts with `-`, so no server flag can be injected through a
/// model name.
pub(crate) fn resolve_custom_model(model: &str) -> Option<CustomModel> {
    let argument =
        |spec: &str| (!spec.is_empty() && !spec.starts_with('-')).then(|| spec.to_owned());
    let owned = |spec: &str| {
        let file = PathBuf::from(spec);
        file.is_file().then_some(file)
    };
    if let Some(spec) = model.strip_prefix("speech:") {
        let arg = argument(spec)?;
        // speech.cpp also serves its own catalog and Hugging Face ids, which
        // name no file on disk.
        let local_file = owned(spec);
        return Some(CustomModel {
            engine: Engine::Speech,
            arg,
            local_file,
        });
    }
    for (prefix, engine) in [("llama:", Engine::Llama), ("whisper:", Engine::Whisper)] {
        if let Some(path) = model.strip_prefix(prefix) {
            let arg = argument(path)?;
            return Some(CustomModel {
                engine,
                arg,
                local_file: Some(PathBuf::from(path)),
            });
        }
    }
    let engine = if model.ends_with(".gguf") {
        Engine::Llama
    } else if model.ends_with(".bin") {
        Engine::Whisper
    } else {
        return None;
    };
    let arg = argument(model)?;
    Some(CustomModel {
        engine,
        arg,
        local_file: Some(PathBuf::from(model)),
    })
}

pub(super) struct Launch {
    /// The model the server runs: a catalog id or the operator's own name,
    /// and the key the server is kept under.
    pub id: String,
    pub engine: Engine,
    /// Approximate resident memory while loaded.
    pub memory_mb: u64,
    /// The catalog entry, when the model is one of ours.
    pub spec: Option<&'static Spec>,
    /// A model speech.cpp resolves itself, such as a Hugging Face id; its
    /// weights are a positional argument there instead of a file we hold.
    pub model_arg: Option<String>,
    /// Where speech.cpp keeps the models it downloads itself.
    pub speech_model_dir: Option<PathBuf>,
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
                    evict(&mut servers, &launch);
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

    pub(super) async fn list(&self) -> Vec<Running> {
        let mut servers = self.servers.lock().await;
        let mut list: Vec<Running> = servers
            .values_mut()
            .filter_map(|server| server.alive().then(|| server.view()))
            .collect();
        list.sort_by(|a, b| a.model.cmp(&b.model));
        list
    }
}

/// One running server as [`evictions`] weighs it.
struct Occupant {
    id: String,
    memory_mb: u64,
    gpu: bool,
    resident: bool,
    ready: bool,
    last_used: Instant,
}

/// Stops the least recently used on-demand servers of `launch`'s placement
/// until its model fits the budget that placement allows.
///
/// A CPU-placed speech model and a GPU-placed chat model draw on two different
/// pools, so one never evicts the other.
fn evict(servers: &mut HashMap<String, Server>, launch: &Launch) {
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
            last_used: server.last_used,
        })
        .collect();
    for id in evictions(&occupants, budget_mb, launch.memory_mb, launch.gpu) {
        servers.remove(&id);
    }
}

/// The servers to stop, oldest first, so that `needed_mb` fits `budget_mb`
/// beside the on-demand servers already placed on `gpu`.
fn evictions(occupants: &[Occupant], budget_mb: u64, needed_mb: u64, gpu: bool) -> Vec<String> {
    if budget_mb == 0 {
        return Vec::new();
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
        .filter(|occupant| !occupant.resident && occupant.ready)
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
    stopped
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
    // speech.cpp takes its model as a positional argument after `serve`,
    // spells its thread count in full and takes no key.
    if launch.engine == Engine::Speech {
        let model = launch.model_arg.clone().or_else(|| {
            files
                .next()
                .map(|weights| weights.to_string_lossy().into_owned())
        });
        args.extend(model);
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
        // Reached only through the branch above.
        Engine::Speech => {}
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
    let embedding = spec.is_some_and(|spec| spec.serves(Use::Embedding));
    let speech = spec.is_some_and(|spec| spec.serves(Use::Speech));
    let push = |args: &mut Vec<String>, items: &[&str]| {
        args.extend(items.iter().map(|item| (*item).to_owned()));
    };
    if let Some(projector) = projector {
        args.extend(["--mmproj".into(), projector.to_string_lossy().into_owned()]);
        if spec.is_some_and(|spec| spec.serves(Use::Vision)) {
            args.extend(["--image-max-tokens".into(), IMAGE_MAX_TOKENS.to_string()]);
        }
    }
    if let Some(key) = key {
        args.extend(["--api-key".into(), key.to_owned()]);
    }
    let context = match spec {
        Some(spec) if embedding => spec.context.min(2048),
        Some(spec) if speech =>
        // A 30 s utterance is about 375 audio tokens plus its transcript;
        // anything wider only grows the compute buffers the model holds.
        {
            spec.context.min(1024)
        }
        Some(spec) if spec.serves(Use::Chat) && !launch.resident => spec.context,
        Some(spec) => spec.context.min(4096),
        // An operator's own model names no context; a conversation's worth
        // keeps its compute buffers small.
        None => 4096,
    };
    args.extend(["-c".into(), context.to_string()]);
    if let Some(spec) = spec {
        args.extend(["--alias".into(), spec.id.into()]);
    }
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
        if spec.is_some_and(|spec| spec.reasoning_off) {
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
        // speech.cpp resolves the model ids it downloads into this folder.
        if let Some(dir) = &launch.speech_model_dir {
            command.env("SPEECH_MODEL_DIR", dir);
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
        id: launch.id.clone(),
        engine: launch.engine,
        memory_mb: launch.memory_mb,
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
        let spec = spec(id).expect("catalog");
        Launch {
            id: spec.id.to_owned(),
            engine: spec.engine,
            memory_mb: spec.memory_mb,
            spec: Some(spec),
            model_arg: None,
            speech_model_dir: None,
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

    #[test]
    fn a_speech_spec_speech_cpp_resolves_itself_is_passed_by_name() {
        let mut custom = launch("haas-ja-v1.0-dialogue", &[], false, false);
        custom.id = "speech:reazonspeech-v2".into();
        custom.model_arg = Some("reazonspeech-v2".into());
        custom.subcommand = Some("serve");
        let args = arguments(&custom, 4107, None);
        assert!(
            has(&args, "serve reazonspeech-v2 --host 127.0.0.1 --port 4107"),
            "{args:?}"
        );
    }

    #[test]
    fn an_operators_own_llama_model_serves_with_plain_defaults() {
        let mut custom = launch("gemma-4-e4b", &["/m/custom.gguf"], true, false);
        custom.id = "llama:/m/custom.gguf".into();
        custom.spec = None;
        custom.engine = Engine::Llama;
        let args = arguments(&custom, 4108, None);
        for expected in [
            "-m /m/custom.gguf",
            "--host 127.0.0.1 --port 4108",
            "-c 4096",
            "--cache-ram 512",
            "--poll 0 -np 1",
            "-fit on",
        ] {
            assert!(has(&args, expected), "{expected}: {args:?}");
        }
        assert!(!has(&args, "--alias"));
        assert!(!has(&args, "-rea off"));
        assert!(!has(&args, "--embedding"));
    }

    #[test]
    fn custom_models_resolve_by_prefix_and_path() {
        let speech = resolve_custom_model("speech:reazonspeech-v2").expect("custom");
        assert_eq!(speech.engine, Engine::Speech);
        assert_eq!(speech.arg, "reazonspeech-v2");
        assert!(speech.local_file.is_none());
        let llama = resolve_custom_model("llama:/m/w.gguf").expect("custom");
        assert_eq!(llama.engine, Engine::Llama);
        assert_eq!(llama.local_file, Some(PathBuf::from("/m/w.gguf")));
        let whisper = resolve_custom_model("whisper:/m/s.bin").expect("custom");
        assert_eq!(whisper.engine, Engine::Whisper);
        assert_eq!(whisper.local_file, Some(PathBuf::from("/m/s.bin")));
        let bare = resolve_custom_model("/m/w.gguf").expect("custom");
        assert_eq!(bare.engine, Engine::Llama);
        assert_eq!(bare.local_file, Some(PathBuf::from("/m/w.gguf")));
        let bin = resolve_custom_model("/m/s.bin").expect("custom");
        assert_eq!(bin.engine, Engine::Whisper);
        // Empty and flag-looking arguments are refused, so no server flag can
        // be injected through a model name.
        for model in [
            "speech:",
            "speech:-x",
            "llama:",
            "llama:-m",
            "whisper:",
            "whisper:-",
            "",
        ] {
            assert_eq!(resolve_custom_model(model), None, "{model:?}");
        }
        // A name that names neither a path nor a prefixed model resolves to
        // nothing; the catalog is consulted before this.
        assert_eq!(resolve_custom_model("gemma-4-e2b"), None);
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
            last_used,
        }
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
            evictions(&occupants, 4000, 500, false),
            ["whisper-small"],
            "the least recently used CPU model goes first"
        );
        assert_eq!(
            evictions(&occupants, 4000, 1400, false),
            ["whisper-small", "qwen3-asr-1.7b"],
            "no GPU-placed model is ever weighed"
        );
        // A GPU-placed chat model leaves the CPU pool alone entirely.
        assert_eq!(evictions(&occupants, 8000, 4000, true), [] as [&str; 0]);
        assert_eq!(evictions(&occupants, 5000, 4000, true), ["qwen3.5-4b"]);
        // Resident models are never handed to the eviction, however tight the
        // budget: only the two on-demand CPU models are weighed at all.
        assert_eq!(
            evictions(&occupants, 1, 4000, false),
            ["whisper-small", "qwen3-asr-1.7b"]
        );
        assert_eq!(evictions(&occupants, 0, 4000, false), [] as [&str; 0]);
    }
}
