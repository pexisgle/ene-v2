//! One local server per model: started on demand, kept while used, stopped
//! when idle or when memory is needed for another.

use super::{
    budget::Budget,
    catalog::{Engine, Spec, Use},
    machine,
};
use crate::error::{ApiError, Reason, reject};
use anyhow::{Result, bail};
use connectrpc::ErrorCode;
use ene_sidecar::process::{self, Child};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Mutex};

/// Where a running server listens and the key it requires.
///
/// Every copy may be kept for as long as its holder likes - a cached model, a
/// work run still waiting on an approval - and keeps nothing alive: a server is
/// protected only by the [`Lease`] each request in flight holds, so the idle
/// time to live runs between requests, as it does for llama-swap.
#[derive(Clone, Debug)]
pub(crate) struct Endpoint {
    /// The model it serves.
    pub spec: &'static Spec,
    /// `http://127.0.0.1:<port>`.
    url: String,
    pub key: Option<String>,
    /// The requests in flight, which only the [`Server`] itself keeps alive: a
    /// copy of an endpoint upgrades nothing and so holds nothing.
    requests: Weak<()>,
}

impl Endpoint {
    /// The address the engine's API starts at.
    pub(crate) fn base(&self) -> String {
        format!("{}{}", self.url, self.spec.engine.profile().api_path)
    }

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

/// Memory, in MiB, a starting model leaves free for everything else.
const START_RESERVE_MB: u64 = 1024;

pub(super) struct Launch {
    pub spec: &'static Spec,
    pub program: PathBuf,
    /// The weights, then the projector.
    pub files: Vec<PathBuf>,
    pub gpu: bool,
    /// A use that stays loaded while its feature is on asked for the model.
    pub resident: bool,
    pub budget: Budget,
}

struct Server {
    launch: Launch,
    child: Child,
    endpoint: Endpoint,
    /// The one handle the endpoint's leases are counted beside: a copy of the
    /// endpoint holds the weak one and so keeps nothing alive.
    _serving: Arc<()>,
    last_used: Instant,
    ready: bool,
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
    /// The servers by the id of their model.
    servers: Mutex<HashMap<&'static str, Server>>,
}

impl Supervisor {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            http: crate::net::client_builder().build()?,
            servers: Mutex::default(),
        })
    }

    /// Where the server of `launch`'s model listens, once it answers.
    pub(super) async fn ensure(&self, launch: Launch) -> Result<Endpoint> {
        let Spec { id, engine, .. } = *launch.spec;
        let endpoint = {
            let mut servers = self.servers.lock().await;
            servers.retain(|_, server| server.child.running());
            if let Some(server) = servers.get_mut(id) {
                server.last_used = Instant::now();
                // One server answers every use of its model, and stays loaded
                // for the use that needs it longest.
                server.launch.resident |= launch.resident;
                if server.ready {
                    return Ok(server.endpoint.clone());
                }
                server.endpoint.clone()
            } else {
                make_room(&mut servers, &launch)?;
                let server = spawn(launch)?;
                let endpoint = server.endpoint.clone();
                servers.insert(id, server);
                endpoint
            }
        };
        let started = Instant::now();
        loop {
            if self.healthy(engine, &endpoint).await {
                let mut servers = self.servers.lock().await;
                if let Some(server) = servers.get_mut(id)
                    && server.endpoint == endpoint
                {
                    server.ready = true;
                    server.last_used = Instant::now();
                    return Ok(endpoint);
                }
                bail!(ApiError(
                    ErrorCode::Unavailable,
                    "local server stopped".into()
                ));
            }
            {
                let mut servers = self.servers.lock().await;
                let running = servers
                    .get_mut(id)
                    .is_some_and(|server| server.endpoint == endpoint && server.child.running());
                if !running || started.elapsed() > START_TIMEOUT {
                    servers.retain(|_, server| server.endpoint != endpoint);
                    bail!(reject(Reason::ServerStartFailed));
                }
            }
            tokio::time::sleep(START_POLL).await;
        }
    }

    async fn healthy(&self, engine: Engine, endpoint: &Endpoint) -> bool {
        self.http
            .get(format!("{}{}", endpoint.url, engine.profile().health_path))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// Stops every server whose model `which` selects, and returns once none of
    /// them holds its files any more.
    pub(super) async fn stop(&self, which: impl Fn(&Spec) -> bool) {
        let mut servers = self.servers.lock().await;
        let stopped = servers.extract_if(|_, server| which(server.launch.spec));
        for (_, server) in stopped {
            server.child.stop().await;
        }
    }

    /// Stops servers unused for longer than their kind may idle.
    pub(super) async fn reap(&self) {
        self.servers.lock().await.retain(|_, server| {
            if server.endpoint.leased() {
                server.last_used = Instant::now();
            }
            let Launch {
                budget, resident, ..
            } = &server.launch;
            let idle = budget.allowance(*resident).idle;
            server.child.running() && (!server.ready || server.last_used.elapsed() < idle)
        });
    }
}

/// An on-demand server as [`evictions`] weighs it.
struct Occupant {
    id: &'static str,
    memory_mb: u64,
    /// Still starting, or with a request in flight.
    busy: bool,
    last_used: Instant,
}

/// Stops idle on-demand servers until `launch` fits, or refuses it.
///
/// A CPU-placed speech model and a GPU-placed chat model draw on two different
/// pools, so one never evicts the other. A resident model stops nothing and is
/// never stopped.
fn make_room(servers: &mut HashMap<&'static str, Server>, launch: &Launch) -> Result<()> {
    let allowance = launch.budget.allowance(launch.resident);
    // llama.cpp fits a model into the GPU memory that is free by itself.
    let (allowed_mb, free_mb) = if launch.gpu {
        (allowance.gpu_mb, None)
    } else {
        (allowance.cpu_mb, machine::free_memory_mb())
    };
    let others = servers
        .iter()
        .filter(|(_, server)| {
            !launch.resident && !server.launch.resident && server.launch.gpu == launch.gpu
        })
        .map(|(id, server)| Occupant {
            id,
            memory_mb: server.launch.spec.memory_mb,
            busy: !server.ready || server.endpoint.leased(),
            last_used: server.last_used,
        })
        .collect();
    let Some(stopped) = evictions(others, launch.spec.memory_mb, allowed_mb, free_mb) else {
        bail!(reject(Reason::MemoryInsufficient));
    };
    for id in stopped {
        servers.remove(id);
    }
    Ok(())
}

/// Which of the `others` in a model's pool to stop, least recently used
/// first, so that its `needed_mb` fits what the pool may hold together and the
/// memory that is free, where that is known. A model larger than the whole pool
/// runs alone. `None` when the servers in use leave no room.
fn evictions(
    mut others: Vec<Occupant>,
    needed_mb: u64,
    allowed_mb: u64,
    mut free_mb: Option<u64>,
) -> Option<Vec<&'static str>> {
    let mut held_mb: u64 = others.iter().map(|other| other.memory_mb).sum();
    others.retain(|other| !other.busy);
    others.sort_by_key(|other| other.last_used);
    let mut idle = others.into_iter();
    let mut stopped = Vec::new();
    loop {
        let allowed = held_mb == 0 || held_mb + needed_mb <= allowed_mb;
        let free = free_mb.is_none_or(|free| free >= needed_mb + START_RESERVE_MB);
        if allowed && free {
            return Some(stopped);
        }
        let next = idle.next()?;
        held_mb -= next.memory_mb;
        free_mb = free_mb.map(|free| free + next.memory_mb);
        stopped.push(next.id);
    }
}

/// Images the eye sends are described at this many tokens at most, which
/// bounds the compute and memory one frame takes.
const IMAGE_MAX_TOKENS: u32 = 280;

/// Gives `command` the arguments that start `launch`'s server on `port`. Only
/// llama-server takes a key; the others are guarded by listening on loopback.
fn configure(command: &mut Command, launch: &Launch, port: u16, key: Option<&str>) {
    let engine = launch.spec.engine;
    let threads = launch.budget.allowance(launch.resident).threads.to_string();
    let mut files = launch.files.iter();
    command.args(engine.profile().serve);
    // speech.cpp takes its model without a flag, and VOICEVOX brings its own.
    if matches!(engine, Engine::Llama | Engine::Whisper) {
        command.arg("-m");
    }
    command.args(files.next());
    command.args(["--host", "127.0.0.1", "--port", &port.to_string()]);
    match engine {
        Engine::Llama => {
            command.args(["-t", &threads]);
            configure_llama(command, launch, files.next(), key);
        }
        Engine::Whisper => {
            // One decoder, for greedy decoding instead of best of two, and flash
            // attention, which shrinks the compute buffers that make up most of
            // its memory beyond the weights.
            command.args(["-t", &threads, "-l", "auto", "-bo", "1", "-fa"]);
            if !launch.gpu {
                command.arg("-ng");
            }
        }
        Engine::Speech => {
            let device = if launch.gpu { "auto" } else { "cpu" };
            command.args(["--threads", &threads, "--device", device]);
        }
        Engine::Voicevox => {}
    }
}

fn configure_llama(
    command: &mut Command,
    launch: &Launch,
    projector: Option<&PathBuf>,
    key: Option<&str>,
) {
    let (spec, budget) = (launch.spec, &launch.budget);
    let speech = spec.serves(Use::Speech);
    let chat = spec.serves(Use::Chat);
    let context = spec.context.to_string();
    if let Some(projector) = projector {
        command.arg("--mmproj").arg(projector);
        if spec.serves(Use::Vision) {
            command.args(["--image-max-tokens", &IMAGE_MAX_TOKENS.to_string()]);
        }
    }
    if let Some(key) = key {
        command.args(["--api-key", key]);
    }
    command.args(["-c", &context, "--alias", spec.id]);
    // One request at a time, without busy-waiting. A model that only works in
    // the background yields the CPU to whatever the person is doing; one they
    // wait for keeps its priority, since a 60 fps avatar must not starve it.
    let priority = if chat || speech { "0" } else { "-1" };
    command.args(["--prio", priority, "--poll", "0", "-np", "1"]);
    // A prompt cache pays off only where consecutive turns share a prefix.
    let cache_mb = if chat { budget.cache_ram_mb } else { 0 };
    command.args(["--cache-ram", &cache_mb.to_string()]);
    // The weights are mapped, so the system may reclaim them.
    command.args(["--load-mode", "mmap"]);
    if launch.gpu {
        let margin_mb = budget.gpu_margin_mb.to_string();
        command.args(["-fit", "on", "--fit-target", &margin_mb]);
    } else {
        command.args(["--device", "none", "-ngl", "0"]);
        if projector.is_some() {
            command.arg("--no-mmproj-offload");
        }
    }
    if spec.serves(Use::Embedding) {
        // A batch holds whole inputs, which never exceed the context.
        command.args(["--embedding", "-b", &context, "-ub", &context]);
    } else if speech {
        // Flash attention shrinks the buffers the audio projector's attention
        // needs, and one batch holds a whole utterance's embeddings, so the
        // server prefills it in far fewer steps.
        command.args(["-fa", "on", "-b", &context, "-ub", &context, "--jinja"]);
    } else {
        command.args(["-fa", "on", "--jinja", "-ctk", "q8_0", "-ctv", "q8_0"]);
        if spec.reasoning_off {
            command.args(["-rea", "off"]);
        }
    }
}

/// Runs a server where it is, since a prebuilt one loads its libraries from its
/// own folder.
pub(super) fn command(program: &Path) -> Command {
    let dir = program.parent();
    let mut command = process::prepare(program, dir);
    if cfg!(target_os = "linux") {
        let inherited = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
        let dirs = dir.map(Path::to_owned).into_iter();
        let dirs = dirs.chain(std::env::split_paths(&inherited));
        command.envs(std::env::join_paths(dirs).map(|paths| ("LD_LIBRARY_PATH", paths)));
    }
    command
}

fn spawn(launch: Launch) -> Result<Server> {
    let port = process::free_port()?;
    let key = launch
        .spec
        .engine
        .profile()
        .takes_key
        .then(|| {
            let mut bytes = [0_u8; 24];
            getrandom::fill(&mut bytes).map(|()| hex::encode(bytes))
        })
        .transpose()
        .map_err(|_| anyhow::anyhow!("random key unavailable"))?;
    let mut command = command(&launch.program);
    configure(&mut command, &launch, port, key.as_deref());
    let child = process::start(command).map_err(|_| {
        ApiError(
            ErrorCode::FailedPrecondition,
            "the local server could not be started".into(),
        )
    })?;
    let serving = Arc::new(());
    Ok(Server {
        child,
        endpoint: Endpoint {
            spec: launch.spec,
            url: format!("http://127.0.0.1:{port}"),
            key,
            requests: Arc::downgrade(&serving),
        },
        launch,
        _serving: serving,
        last_used: Instant::now(),
        ready: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::{
        catalog::{MODELS, spec},
        machine::machine,
    };

    /// Every server listens on loopback alone, and is given what the use of its
    /// model needs: what a person waits for keeps its priority, what stays loaded
    /// stays small, and only what it was placed on is used.
    #[test]
    fn a_server_is_started_for_what_its_model_does() {
        type Words = &'static [&'static str];
        let cases: [(&str, bool, bool, Words, Words); 9] = [
            ("voicevox", false, false, &[], &["-m", "secret"]),
            (
                "gemma-4-e4b",
                true,
                false,
                &[
                    "-m /m/0",
                    "--mmproj /m/1 --image-max-tokens 280",
                    "--api-key secret",
                    "-t 4",
                    "-c 8192",
                    "--prio 0 --poll 0 -np 1",
                    "--cache-ram 256",
                    "-fit on --fit-target 4096",
                    "-ctk q8_0 -ctv q8_0",
                    "-rea off",
                ],
                &["--device", "--embedding"],
            ),
            (
                "qwen3-asr-0.6b",
                false,
                false,
                &[
                    "--mmproj /m/1",
                    "-c 1024",
                    "--prio 0",
                    "--cache-ram 0",
                    "--device none -ngl 0 --no-mmproj-offload",
                    "-fa on -b 1024 -ub 1024",
                ],
                &["--image-max-tokens", "-ctk", "--embedding"],
            ),
            (
                "embeddinggemma-2",
                false,
                true,
                &[
                    "-t 2",
                    "-c 2048",
                    "--prio -1",
                    "--cache-ram 0",
                    "--device none -ngl 0",
                    "--embedding -b 2048 -ub 2048",
                ],
                &["-fa", "--jinja"],
            ),
            (
                "qwen3.5-0.8b",
                false,
                true,
                &["-c 4096", "--prio -1", "--cache-ram 0", "-rea off"],
                &["--embedding"],
            ),
            (
                "whisper-small",
                false,
                false,
                &["-m /m/0", "-t 4 -l auto -bo 1 -fa -ng"],
                &["secret"],
            ),
            ("whisper-small", true, false, &[], &["-ng"]),
            (
                "parakeet-tdt-ctc-0.6b-ja-dialogue",
                false,
                false,
                &["serve /m/0 --host", "--threads 4 --device cpu"],
                &["-m", "secret"],
            ),
            (
                "parakeet-tdt-ctc-0.6b-ja-dialogue",
                true,
                false,
                &["--device auto"],
                &[],
            ),
        ];
        for (id, gpu, resident, given, withheld) in cases {
            let spec = spec(id).expect("catalog");
            let files = 0..spec.files.len();
            let launch = Launch {
                spec,
                program: PathBuf::from("server"),
                files: files.map(|index| format!("/m/{index}").into()).collect(),
                gpu,
                resident,
                budget: Budget::of(&machine(16, Some(8)), ene_rpc::ResourceLevel::Light),
            };
            let mut command = Command::new(&launch.program);
            configure(&mut command, &launch, 4100, Some("secret"));
            let arguments: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect();
            let arguments = format!(" {} ", arguments.join(" "));
            let has = |words: &str| arguments.contains(&format!(" {words} "));
            assert!(has("--host 127.0.0.1 --port 4100"), "{arguments}");
            for words in given {
                assert!(has(words), "{id} misses {words}:{arguments}");
            }
            for words in withheld {
                assert!(!has(words), "{id} has {words}:{arguments}");
            }
        }
    }

    /// A server idle for `idle_seconds`.
    fn occupant(id: &'static str, memory_mb: u64, idle_seconds: u64) -> Occupant {
        Occupant {
            id,
            memory_mb,
            busy: false,
            last_used: Instant::now()
                .checked_sub(Duration::from_secs(idle_seconds))
                .expect("a clock that ran that long"),
        }
    }

    /// A server is protected only by a request in flight: a copy of its endpoint,
    /// left in a cached model or a run waiting on an approval, keeps nothing
    /// alive, however long it is kept.
    #[test]
    fn a_copy_of_an_endpoint_keeps_nothing_alive_and_a_lease_does() {
        let serving = Arc::new(());
        let endpoint = Endpoint {
            spec: &MODELS[0],
            url: "http://127.0.0.1:4100".into(),
            key: None,
            requests: Arc::downgrade(&serving),
        };
        let copy = endpoint.clone();
        assert!(!endpoint.leased());
        let lease = copy.hold().expect("the server is running");
        assert!(endpoint.leased());
        drop(lease);
        assert!(!endpoint.leased());
    }

    #[test]
    fn the_least_recently_used_servers_stop_until_the_model_fits() {
        let others = || {
            vec![
                occupant("newest", 3000, 0),
                occupant("oldest", 600, 60),
                occupant("older", 2000, 30),
            ]
        };
        let stopped = |allowed_mb| evictions(others(), 500, allowed_mb, None);
        assert_eq!(stopped(6100), Some(vec![]));
        assert_eq!(stopped(6000), Some(vec!["oldest"]));
        assert_eq!(stopped(4000), Some(vec!["oldest", "older"]));
    }

    #[test]
    fn a_server_in_use_is_never_stopped_and_may_leave_no_room() {
        let others = || {
            let mut held = occupant("held", 6000, 600);
            held.busy = true;
            vec![held, occupant("idle", 1500, 0)]
        };
        assert_eq!(
            evictions(others(), 2000, 8000, None),
            Some(vec!["idle"]),
            "the one in use stays although it is older"
        );
        assert_eq!(evictions(others(), 4000, 8000, None), None);
    }

    #[test]
    fn a_model_larger_than_its_whole_allowance_runs_alone() {
        assert_eq!(evictions(Vec::new(), 9000, 4000, None), Some(vec![]));
        assert_eq!(
            evictions(vec![occupant("other", 1000, 0)], 9000, 4000, None),
            Some(vec!["other"])
        );
    }

    #[test]
    fn a_model_starts_only_into_memory_that_is_or_can_be_freed() {
        let start = |free_mb| evictions(vec![occupant("idle", 2000, 0)], 3000, 8000, Some(free_mb));
        assert_eq!(start(3000 + START_RESERVE_MB), Some(vec![]));
        assert_eq!(start(1000 + START_RESERVE_MB), Some(vec!["idle"]));
        assert_eq!(start(999 + START_RESERVE_MB), None);
    }
}
