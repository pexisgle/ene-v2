//! The local inference runtime the host manages itself.
//!
//! The host downloads prebuilt llama.cpp, whisper.cpp and speech.cpp servers
//! that suit the machine, verifies them against their published SHA-256, and
//! runs one server per model as a contained child on a loopback port with a
//! fresh API key. A connection with the `local` adapter reaches them through
//! the ordinary OpenAI-compatible path. Downloads, installs and updates run as
//! one cancellable job at a time; the actor applies their result only while
//! the job is still the current one.
pub(crate) mod budget;
pub(crate) mod catalog;
mod download;
pub(crate) mod hardware;
pub(crate) mod recommend;
mod source;
mod supervisor;

use crate::error::{ApiError, invalid, missing};
use anyhow::{Context as _, Result, bail};
use budget::{Budget, Level};
use catalog::{Engine, Spec, Use};
use connectrpc::ErrorCode;
use ene_rpc::{self as w, ModelKind, model_selection::Role};
use hardware::{Backend, Hardware};
use parking_lot::Mutex;
use recommend::engine_backend;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(crate) use supervisor::Endpoint;

/// The managed connection's id and its fixed logical endpoint. The real port
/// changes with every start, so it is never part of the connection: vectors
/// and credentials bound to the connection survive restarts.
pub(crate) const CONNECTION_ID: &str = "ene-local";
pub(crate) const ENDPOINT: &str = "local://ene";
pub(crate) const ADAPTER: &str = "local";

/// Memory a CPU model leaves free for everything else when it starts.
const START_RESERVE_MB: u64 = 1024;
/// One mebibyte, as the launch estimates weigh a model.
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Installed {
    #[serde(default)]
    engines: BTreeMap<Engine, EngineInstall>,
    #[serde(default)]
    models: BTreeMap<String, ModelInstall>,
    /// How much of the machine the models may use.
    #[serde(default)]
    level: Level,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EngineInstall {
    tag: String,
    backend: Backend,
    /// The install folder, relative to the runtime root.
    dir: String,
    /// The server executable, relative to the runtime root.
    server: String,
    #[serde(default)]
    previous: Option<Box<EngineInstall>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ModelInstall {
    /// Weights first, then the projector; relative to the runtime root.
    files: Vec<String>,
    /// Installed for a use that keeps it loaded while its feature is on.
    #[serde(default)]
    resident: bool,
}

#[derive(Clone, Debug, Default)]
struct Job {
    id: String,
    generation: u64,
    stage: String,
    done: u64,
    total: u64,
    running: bool,
    error: String,
    cancel: Option<CancellationToken>,
}

#[derive(Clone)]
pub(crate) struct Local(Arc<Inner>);

struct Inner {
    root: PathBuf,
    http: reqwest::Client,
    installed: Mutex<Installed>,
    job: Mutex<Job>,
    hardware: Mutex<Option<Hardware>>,
    latest: Mutex<BTreeMap<Engine, String>>,
    servers: supervisor::Supervisor,
}

/// What a finished setup asks the actor to apply.
#[derive(Debug)]
pub(crate) struct Applied {
    pub generation: u64,
    pub choices: Vec<(Use, &'static Spec)>,
    pub companion_id: String,
}

impl Local {
    /// The runtime kept under `state/local`, or under `ENE_HOST_LOCAL_DIR`.
    pub(crate) fn new(state: &Path) -> Result<Self> {
        let root = std::env::var_os("ENE_HOST_LOCAL_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| state.join("local"));
        // Large downloads may take long, so only connecting and each read are
        // bounded.
        let http = crate::net::client_builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        let installed = std::fs::read(root.join("installed.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Ok(Self(Arc::new(Inner {
            servers: supervisor::Supervisor::new(http.clone()),
            root,
            http,
            installed: Mutex::new(installed),
            job: Mutex::default(),
            hardware: Mutex::default(),
            latest: Mutex::default(),
        })))
    }

    fn root(&self) -> &Path {
        &self.0.root
    }

    fn save(&self) -> Result<()> {
        let installed = self.0.installed.lock().clone();
        std::fs::create_dir_all(self.root())?;
        let temporary = self.root().join("installed.json.tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(&installed)?)?;
        std::fs::rename(temporary, self.root().join("installed.json"))?;
        Ok(())
    }

    /// The installed models that serve `role`, or all of them for no role.
    pub(crate) fn models_for(&self, role: Option<Role>) -> Vec<String> {
        let installed = self.0.installed.lock();
        catalog::MODELS
            .iter()
            .filter(|spec| installed.models.contains_key(spec.id))
            .filter(|spec| {
                role.is_none_or(|role| purpose_of(role).is_some_and(|purpose| spec.serves(purpose)))
            })
            .map(|spec| spec.id.to_owned())
            .collect()
    }

    /// Starts the server for `model` when it is not running and returns where
    /// it listens. `model` is a catalog id or an operator-supplied one.
    pub(crate) async fn ensure(&self, model: &str, cancel: &CancellationToken) -> Result<Endpoint> {
        let launch = match catalog::spec(model) {
            Some(spec) => self.catalog_launch(spec, model).await?,
            None => self.custom_launch(model).await?,
        };
        self.0.servers.ensure(launch, cancel).await
    }

    /// The launch of an installed catalog model.
    async fn catalog_launch(&self, spec: &'static Spec, model: &str) -> Result<supervisor::Launch> {
        let install = self
            .0
            .installed
            .lock()
            .models
            .get(model)
            .cloned()
            .ok_or(ApiError(
                ErrorCode::FailedPrecondition,
                "local model is not installed",
            ))?;
        let program = self.server_program(spec.engine)?;
        let files: Vec<PathBuf> = install
            .files
            .iter()
            .map(|file| self.root().join(file))
            .collect();
        let hardware = self.hardware().await;
        let budget = self.budget(&hardware);
        let gpu = self.on_gpu(spec, install.resident, &budget);
        if !gpu && !self.0.servers.running(spec.id).await {
            self.check_room(spec.memory_mb, install.resident).await?;
        }
        Ok(supervisor::Launch {
            id: spec.id.to_owned(),
            engine: spec.engine,
            memory_mb: spec.memory_mb,
            spec: Some(spec),
            model_arg: None,
            speech_model_dir: self.speech_model_dir(spec.engine),
            subcommand: subcommand(&program, spec.engine),
            program,
            files,
            gpu,
            resident: install.resident,
            // Each placement keeps its own ceiling: a CPU-placed
            // speech model never reclaims the memory of a GPU-placed
            // chat model, nor the other way round.
            cpu_budget_mb: budget.on_demand_cpu_mb,
            gpu_budget_mb: budget.on_demand_gpu_mb,
            cache_ram_mb: budget.cache_ram_mb,
            threads: if install.resident {
                budget::RESIDENT_THREADS.min(budget.threads)
            } else {
                budget.threads
            },
            gpu_margin_mb: budget.gpu_margin_mb,
        })
    }

    /// The launch of a model the operator named directly: a speech.cpp model
    /// spec or a weights file on disk. It is never resident, so it loads
    /// when asked and unloads soon after.
    async fn custom_launch(&self, model: &str) -> Result<supervisor::Launch> {
        let custom = supervisor::resolve_custom_model(model)
            .ok_or_else(|| invalid("unknown local model"))?;
        // llama.cpp and whisper.cpp need their weights on disk; speech.cpp
        // resolves its own catalog and Hugging Face ids, which name no file,
        // and a local one must be the GGUF it loads.
        let weights = match custom.engine {
            Engine::Speech => match &custom.local_file {
                None => None,
                Some(file) if is_gguf(file) => Some(file.clone()),
                Some(_) => bail!(ApiError(
                    ErrorCode::FailedPrecondition,
                    "the local model file does not exist",
                )),
            },
            Engine::Llama | Engine::Whisper => match &custom.local_file {
                Some(file) if file.is_file() => Some(file.clone()),
                _ => bail!(ApiError(
                    ErrorCode::FailedPrecondition,
                    "the local model file does not exist",
                )),
            },
        };
        // A file on disk weighs its size plus its compute buffers; a model
        // speech.cpp downloads itself is assumed to weigh about this much
        // until the server reports otherwise.
        let memory_mb = match &weights {
            Some(file) => std::fs::metadata(file)?.len().div_ceil(MIB) + 512,
            None => 1500,
        };
        let program = self.server_program(custom.engine)?;
        let hardware = self.hardware().await;
        let budget = self.budget(&hardware);
        let gpu = self.engine_on_gpu(custom.engine, memory_mb, false, &budget);
        if !gpu && !self.0.servers.running(model).await {
            self.check_room(memory_mb, false).await?;
        }
        Ok(supervisor::Launch {
            id: model.to_owned(),
            engine: custom.engine,
            memory_mb,
            spec: None,
            model_arg: (custom.engine == Engine::Speech && weights.is_none())
                .then(|| custom.arg.clone()),
            speech_model_dir: self.speech_model_dir(custom.engine),
            subcommand: subcommand(&program, custom.engine),
            program,
            files: weights.into_iter().collect(),
            gpu,
            resident: false,
            cpu_budget_mb: budget.on_demand_cpu_mb,
            gpu_budget_mb: budget.on_demand_gpu_mb,
            cache_ram_mb: budget.cache_ram_mb,
            threads: budget.threads,
            gpu_margin_mb: budget.gpu_margin_mb,
        })
    }

    /// Starts `model`'s server in the background, so the turn that first needs
    /// it does not wait for a load. A failure is logged and forgotten: the next
    /// use starts the model again.
    #[allow(dead_code, reason = "the voice turn pre-warms its models through this")]
    pub(crate) fn warm(&self, model: String) {
        let local = self.clone();
        drop(tokio::spawn(async move {
            if let Err(error) = local.ensure(&model, &CancellationToken::new()).await {
                tracing::debug!(%error, "local model could not be warmed");
            }
        }));
    }

    /// Whether `spec` runs on the GPU under the current budget: only with a
    /// GPU build, and only when it fits the share its kind may hold.
    fn on_gpu(&self, spec: &Spec, resident: bool, budget: &Budget) -> bool {
        self.engine_on_gpu(spec.engine, spec.memory_mb, resident, budget)
    }

    /// Whether a model of `engine` runs on the GPU under the current budget:
    /// only with a GPU build, and only when it fits the share its kind may
    /// hold.
    fn engine_on_gpu(
        &self,
        engine: Engine,
        memory_mb: u64,
        resident: bool,
        budget: &Budget,
    ) -> bool {
        let backend = self
            .0
            .installed
            .lock()
            .engines
            .get(&engine)
            .map_or(Backend::Cpu, |install| install.backend);
        let share = if resident {
            budget.resident_gpu_mb
        } else {
            budget.on_demand_gpu_mb
        };
        backend != Backend::Cpu && memory_mb <= share
    }

    /// Where speech.cpp keeps the models it downloads itself, created on
    /// demand; the server reads the folder from its environment.
    fn speech_model_dir(&self, engine: Engine) -> Option<PathBuf> {
        if engine != Engine::Speech {
            return None;
        }
        let dir = self.root().join("models/speech");
        drop(std::fs::create_dir_all(&dir));
        Some(dir)
    }

    /// Refuses to start a CPU model the free memory cannot hold, counting what
    /// stopping idle on-demand models would free.
    async fn check_room(&self, memory_mb: u64, resident: bool) -> Result<()> {
        let Some(available) = hardware::available_memory_mb() else {
            return Ok(());
        };
        let reclaimable = if resident {
            0
        } else {
            self.0.servers.on_demand_mb().await
        };
        if available + reclaimable < memory_mb + START_RESERVE_MB {
            bail!(ApiError(
                ErrorCode::ResourceExhausted,
                "not enough free memory to start the local model now"
            ));
        }
        Ok(())
    }

    /// Stops servers nobody used for a while.
    pub(crate) async fn reap(&self) {
        let hardware = self.hardware().await;
        let idle = self.budget(&hardware).idle;
        self.0
            .servers
            .reap(idle, budget::RESIDENT_IDLE.max(idle))
            .await;
    }

    pub(crate) async fn stop_all(&self) {
        self.0.servers.stop(|_| true).await;
    }

    fn level(&self) -> Level {
        self.0.installed.lock().level
    }

    fn budget(&self, hardware: &Hardware) -> Budget {
        Budget::of(hardware, self.level())
    }

    /// Changes how much of the machine the models may use. Running servers
    /// stop so the next use starts them under the new budget.
    pub(crate) async fn set_level(&self, level: &str) -> Result<()> {
        let level = Level::parse(level).ok_or_else(|| invalid("unknown resource level"))?;
        self.0.installed.lock().level = level;
        self.save()?;
        self.0.servers.stop(|_| true).await;
        Ok(())
    }

    /// The server to run for `engine`: the operator's, or the installed one.
    fn server_program(&self, engine: Engine) -> Result<PathBuf> {
        if let Some(path) = external_server(engine)? {
            return Ok(path);
        }
        let installed = self.0.installed.lock();
        let install = installed.engines.get(&engine).ok_or(ApiError(
            ErrorCode::FailedPrecondition,
            "local server is not installed",
        ))?;
        Ok(self.root().join(&install.server))
    }

    async fn hardware(&self) -> Hardware {
        if let Some(hardware) = self.0.hardware.lock().clone() {
            return hardware;
        }
        let mut hardware = Hardware::detect(self.root()).await;
        if let Ok(program) = self.server_program(Engine::Llama)
            && let Some(report) = probe_server(&program, Engine::Llama, "--list-devices").await
        {
            hardware.refine(hardware::parse_devices(&report));
        }
        *self.0.hardware.lock() = Some(hardware.clone());
        hardware
    }

    /// Everything the settings page shows.
    pub(crate) async fn status(&self) -> w::LocalRuntime {
        let hardware = self.hardware().await;
        let level = self.level();
        let plan = recommend::plan(
            &hardware,
            level,
            &[Use::Embedding, Use::Vision, Use::Chat, Use::Speech],
            &[],
        );
        let servers = self.servers().await;
        let installed = self.0.installed.lock().clone();
        let latest = self.0.latest.lock().clone();
        let target = |backend| source::Target {
            os: hardware.os.clone(),
            arch: hardware.arch.clone(),
            backend,
            cuda: hardware.cuda,
        };
        let engines = Engine::ALL
            .into_iter()
            .map(|engine| {
                let install = installed.engines.get(&engine);
                let external = external_server(engine).ok().flatten().is_some();
                w::LocalEngine {
                    engine: engine.name().into(),
                    version: install.map_or_else(String::new, |install| install.tag.clone()),
                    backend: install
                        .map_or(plan.backend, |install| install.backend)
                        .name()
                        .into(),
                    latest_version: latest.get(&engine).cloned().unwrap_or_default(),
                    external,
                    available: external
                        || install.is_some()
                        || prebuilt(
                            engine,
                            &target(engine_backend(engine, &hardware, plan.backend)),
                        ),
                    ..Default::default()
                }
            })
            .collect();
        let job = self.0.job.lock().clone();
        w::LocalRuntime {
            hardware: Some(w::LocalHardware {
                os: hardware.os.clone(),
                arch: hardware.arch.clone(),
                memory_mb: hardware.memory_mb,
                available_memory_mb: hardware.available_mb,
                cpus: hardware.cpus,
                gpus: hardware
                    .gpus
                    .iter()
                    .map(|gpu| w::LocalGpu {
                        name: gpu.name.clone(),
                        memory_mb: gpu.memory_mb,
                        free_memory_mb: gpu.free_mb,
                        vendor: gpu.vendor.name().into(),
                        integrated: gpu.integrated,
                        ..Default::default()
                    })
                    .collect(),
                vulkan: hardware.vulkan,
                cuda: hardware.cuda.map_or(0, |(major, _)| major),
                cuda_version: hardware
                    .cuda
                    .map_or_else(String::new, |(major, minor)| format!("{major}.{minor}")),
                disk_free_mb: hardware.disk_free_mb,
                ..Default::default()
            })
            .into(),
            engines,
            catalog: catalog::MODELS
                .iter()
                .map(|spec| w::LocalModel {
                    id: spec.id.into(),
                    label: spec.label.into(),
                    roles: spec
                        .uses
                        .iter()
                        .flat_map(|purpose| roles_of(*purpose))
                        .map(|role| (*role).into())
                        .collect(),
                    download_mb: spec.download_mb(),
                    memory_mb: spec.memory_mb,
                    license: spec.license.into(),
                    license_url: spec.license_url.into(),
                    installed: installed.models.contains_key(spec.id),
                    embedding_dimensions: spec.dimensions,
                    image_input: spec.serves(Use::Vision),
                    engine: spec.engine.name().into(),
                    ..Default::default()
                })
                .collect(),
            recommendation: Some(recommendation(&plan)).into(),
            job: Some(job_message(&job)).into(),
            connection_id: if installed.models.is_empty() {
                String::new()
            } else {
                CONNECTION_ID.into()
            },
            resource_level: level.name().into(),
            budget: Some(w::LocalBudget {
                resident_memory_mb: plan.budget.resident_cpu_mb,
                resident_gpu_mb: plan.budget.resident_gpu_mb,
                on_demand_memory_mb: plan.budget.on_demand_cpu_mb,
                on_demand_gpu_mb: plan.budget.on_demand_gpu_mb,
                idle_seconds: u32::try_from(plan.budget.idle.as_secs()).unwrap_or(u32::MAX),
                ..Default::default()
            })
            .into(),
            servers,
            ..Default::default()
        }
    }

    /// The running servers and the memory each holds now.
    async fn servers(&self) -> Vec<w::LocalServer> {
        let running = self.0.servers.list().await;
        let pids: Vec<u32> = running.iter().filter_map(|server| server.pid).collect();
        let memory = tokio::task::spawn_blocking(move || hardware::process_memory_mb(&pids))
            .await
            .unwrap_or_default();
        running
            .into_iter()
            .map(|server| w::LocalServer {
                model_id: server.model,
                memory_mb: server
                    .pid
                    .and_then(|pid| memory.iter().find(|(id, _)| *id == pid))
                    .map_or(0, |(_, mb)| *mb),
                gpu: server.gpu,
                resident: server.resident,
                ready: server.ready,
                ..Default::default()
            })
            .collect()
    }

    /// Claims the single job slot for a new job.
    fn begin(&self, stage: &str, shutdown: &CancellationToken) -> Result<(u64, CancellationToken)> {
        let mut job = self.0.job.lock();
        if job.running {
            bail!(ApiError(
                ErrorCode::Aborted,
                "another local runtime job is running"
            ));
        }
        let cancel = shutdown.child_token();
        *job = Job {
            id: crate::actor::id(),
            generation: job.generation + 1,
            stage: stage.into(),
            running: true,
            cancel: Some(cancel.clone()),
            ..Job::default()
        };
        Ok((job.generation, cancel))
    }

    pub(crate) fn job(&self) -> w::LocalJob {
        job_message(&self.0.job.lock())
    }

    /// Whether `generation` is still the job the operator is waiting for.
    pub(crate) fn current(&self, generation: u64) -> bool {
        let job = self.0.job.lock();
        job.generation == generation
            && job.running
            && job
                .cancel
                .as_ref()
                .is_some_and(|cancel| !cancel.is_cancelled())
    }

    fn stage(&self, generation: u64, stage: &str, total: u64) {
        let mut job = self.0.job.lock();
        if job.generation == generation {
            stage.clone_into(&mut job.stage);
            job.done = 0;
            job.total = total;
        }
    }

    /// Ends job `generation` with `outcome`.
    pub(crate) fn finish(&self, generation: u64, failure: Option<&anyhow::Error>) {
        let mut job = self.0.job.lock();
        if job.generation != generation {
            return;
        }
        job.running = false;
        job.cancel = None;
        match failure {
            None => {
                "done".clone_into(&mut job.stage);
                job.error.clear();
            }
            Some(error) => {
                job.error = match error.downcast_ref::<ApiError>() {
                    Some(ApiError(_, message)) => (*message).to_owned(),
                    None => "local runtime job failed".to_owned(),
                };
                tracing::warn!("local runtime job failed");
            }
        }
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = &self.0.job.lock().cancel {
            cancel.cancel();
        }
    }

    /// Starts a setup job and returns at once with its handle; `run` resolves
    /// when the installs finish, with what the actor should apply.
    pub(crate) fn setup(
        &self,
        request: w::LocalSetupRequest,
        shutdown: &CancellationToken,
    ) -> Result<(
        w::LocalJob,
        impl Future<Output = Result<Applied>> + Send + 'static,
    )> {
        let mut wanted = Vec::new();
        for role in &request.roles {
            let role = role
                .as_known()
                .ok_or_else(|| invalid("unknown model role"))?;
            wanted.extend(purpose_of(role));
        }
        let mut forced = Vec::new();
        for choice in &request.choices {
            let role = choice
                .role
                .as_known()
                .ok_or_else(|| invalid("unknown model role"))?;
            let spec =
                catalog::spec(&choice.model_id).ok_or_else(|| missing("unknown local model"))?;
            let purpose = purpose_of(role).ok_or_else(|| invalid("role cannot run locally"))?;
            if !spec.serves(purpose) {
                return Err(invalid("local model cannot serve this role"));
            }
            forced.push((purpose, spec));
            wanted.push(purpose);
        }
        if wanted.is_empty() {
            return Err(invalid("choose at least one role to run locally"));
        }
        let backend = if request.backend.is_empty() {
            None
        } else {
            Some(Backend::parse(&request.backend).ok_or_else(|| invalid("unknown backend"))?)
        };
        if !request.resource_level.is_empty() {
            let level = Level::parse(&request.resource_level)
                .ok_or_else(|| invalid("unknown resource level"))?;
            if self.0.job.lock().running {
                bail!(ApiError(
                    ErrorCode::Aborted,
                    "another local runtime job is running"
                ));
            }
            self.0.installed.lock().level = level;
        }
        let (generation, cancel) = self.begin("preparing", shutdown)?;
        let job = self.job();
        let local = self.clone();
        let companion_id = request.companion_id;
        let run = async move {
            let outcome = local
                .run_setup(generation, &wanted, &forced, backend, &cancel)
                .await;
            match outcome {
                Ok(choices) => Ok(Applied {
                    generation,
                    choices,
                    companion_id,
                }),
                Err(error) => {
                    local.finish(generation, Some(&error));
                    Err(error)
                }
            }
        };
        Ok((job, run))
    }

    async fn run_setup(
        &self,
        generation: u64,
        wanted: &[Use],
        forced: &[(Use, &'static Spec)],
        backend: Option<Backend>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(Use, &'static Spec)>> {
        self.stage(generation, "detecting hardware", 0);
        *self.0.hardware.lock() = None;
        let hardware = self.hardware().await;
        let mut plan = recommend::plan(&hardware, self.level(), wanted, forced);
        // An explicit choice wins; otherwise a build already installed stays
        // while the machine can still run it.
        let installed = self
            .0
            .installed
            .lock()
            .engines
            .get(&Engine::Llama)
            .map(|install| install.backend)
            .filter(|installed| plan.backends.contains(installed));
        if let Some(backend) = backend.or(installed) {
            plan.backend = backend;
        }
        if plan.choices.is_empty() {
            bail!(ApiError(
                ErrorCode::ResourceExhausted,
                "this machine has too little memory for the chosen roles"
            ));
        }
        let needed: u64 = plan.download_mb;
        if hardware.disk_free_mb > 0 && hardware.disk_free_mb < needed + 512 {
            bail!(ApiError(
                ErrorCode::ResourceExhausted,
                "not enough free disk space for the local models"
            ));
        }
        let target = source::Target {
            os: hardware.os.clone(),
            arch: hardware.arch.clone(),
            backend: plan.backend,
            cuda: hardware.cuda,
        };
        let engines: Vec<Engine> = Engine::ALL
            .into_iter()
            .filter(|engine| {
                plan.choices
                    .iter()
                    .any(|choice| choice.model.engine == *engine)
            })
            .collect();
        for engine in engines {
            if external_server(engine)?.is_some() {
                continue;
            }
            let current = self.0.installed.lock().engines.get(&engine).cloned();
            let mut target = source::Target {
                backend: engine_backend(engine, &hardware, target.backend),
                ..target.clone()
            };
            loop {
                if current
                    .as_ref()
                    .is_some_and(|install| install.backend == target.backend)
                {
                    break;
                }
                if !prebuilt(engine, &target) {
                    bail!(ApiError(
                        ErrorCode::FailedPrecondition,
                        "no prebuilt server for this platform; set ENE_HOST_LLAMA_SERVER, ENE_HOST_WHISPER_SERVER or ENE_HOST_SPEECH_SERVER"
                    ));
                }
                match self
                    .install_engine(generation, engine, &target, None, cancel)
                    .await
                {
                    Ok(()) => break,
                    Err(error) => {
                        let Some(next) = error
                            .downcast_ref::<NoDevice>()
                            .and_then(|_| recommend::fallback(&hardware, target.backend))
                        else {
                            return Err(error);
                        };
                        tracing::info!(
                            from = target.backend.name(),
                            to = next.name(),
                            "local build found no GPU; falling back"
                        );
                        target.backend = next;
                    }
                }
            }
        }
        let mut seen = Vec::new();
        for choice in &plan.choices {
            if seen.contains(&choice.model.id) {
                continue;
            }
            seen.push(choice.model.id);
            let resident = plan
                .choices
                .iter()
                .any(|other| other.model.id == choice.model.id && other.resident);
            self.install_model(generation, choice.model, resident, cancel)
                .await?;
        }
        // The server's own device report sharpens the next recommendation.
        *self.0.hardware.lock() = None;
        self.stage(generation, "starting", 0);
        for id in &seen {
            self.ensure(id, cancel).await?;
        }
        Ok(plan
            .choices
            .iter()
            .map(|choice| (choice.purpose, choice.model))
            .collect())
    }

    async fn install_engine(
        &self,
        generation: u64,
        engine: Engine,
        target: &source::Target,
        tag: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.stage(generation, &format!("resolving {}", engine.name()), 0);
        let release = source::release(&self.0.http, engine, tag, target).await?;
        let relative = format!(
            "runtimes/{}/{}-{}",
            engine.name(),
            release.tag,
            target.backend.name()
        );
        let dir = self.root().join(&relative);
        let downloads = self.root().join("downloads");
        let total = release.assets.iter().map(|asset| asset.size).sum();
        self.stage(
            generation,
            &format!("downloading {} {}", engine.name(), release.tag),
            total,
        );
        let mut base = 0;
        let mut archives = Vec::new();
        for asset in &release.assets {
            let path = downloads.join(&asset.name);
            download::fetch(
                &self.0.http,
                asset,
                &path,
                &self.progress(generation, base),
                cancel,
            )
            .await?;
            base += asset.size;
            archives.push(path);
        }
        self.stage(generation, &format!("installing {}", engine.name()), 0);
        let staging = self.root().join(format!("{relative}.staging"));
        if staging.exists() {
            tokio::fs::remove_dir_all(&staging).await?;
        }
        for archive in &archives {
            download::extract(archive.clone(), staging.clone()).await?;
        }
        let server = prepare_server(&staging, engine, target.backend).await?;
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir).await?;
        }
        tokio::fs::rename(&staging, &dir).await?;
        let server = dir.join(server.strip_prefix(&staging)?);
        let server = server
            .strip_prefix(self.root())?
            .to_string_lossy()
            .replace('\\', "/");
        // Running servers belong to the old build.
        self.0
            .servers
            .stop(|running| running.engine == engine)
            .await;
        let stale = {
            let mut installed = self.0.installed.lock();
            let previous = installed.engines.remove(&engine);
            let stale = previous
                .as_ref()
                .and_then(|previous| previous.previous.as_ref())
                .map(|older| older.dir.clone())
                .filter(|older| *older != relative);
            installed.engines.insert(
                engine,
                EngineInstall {
                    tag: release.tag.clone(),
                    backend: target.backend,
                    dir: relative.clone(),
                    server,
                    previous: previous.filter(|previous| previous.dir != relative).map(
                        |mut previous| {
                            previous.previous = None;
                            Box::new(previous)
                        },
                    ),
                },
            );
            stale
        };
        self.save()?;
        if let Some(stale) = stale {
            drop(tokio::fs::remove_dir_all(self.root().join(stale)).await);
        }
        for archive in archives {
            drop(tokio::fs::remove_file(archive).await);
        }
        Ok(())
    }

    async fn install_model(
        &self,
        generation: u64,
        spec: &'static Spec,
        resident: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.stage(generation, &format!("resolving {}", spec.label), 0);
        let mut artifacts = Vec::new();
        for file in spec.files() {
            artifacts.push(source::model_file(&self.0.http, file).await?);
        }
        let total = artifacts.iter().map(|artifact| artifact.size).sum();
        self.stage(generation, &format!("downloading {}", spec.label), total);
        let mut base = 0;
        let mut files = Vec::new();
        for artifact in &artifacts {
            let relative = format!("models/{}/{}", spec.id, artifact.name);
            download::fetch(
                &self.0.http,
                artifact,
                &self.root().join(&relative),
                &self.progress(generation, base),
                cancel,
            )
            .await?;
            base += artifact.size;
            files.push(relative);
        }
        self.0
            .servers
            .stop(|running| running.model == spec.id)
            .await;
        self.0
            .installed
            .lock()
            .models
            .insert(spec.id.to_owned(), ModelInstall { files, resident });
        self.save()
    }

    fn progress(&self, generation: u64, base: u64) -> impl Fn(u64) + Send + Sync + use<> {
        let local = self.clone();
        move |done| {
            let mut job = local.0.job.lock();
            if job.generation == generation {
                job.done = base + done;
            }
        }
    }

    /// Looks up the newest release of every installed engine.
    pub(crate) async fn check_updates(&self) -> Result<()> {
        let hardware = self.hardware().await;
        let installed = self.0.installed.lock().engines.clone();
        for (engine, install) in installed {
            let target = source::Target {
                os: hardware.os.clone(),
                arch: hardware.arch.clone(),
                backend: install.backend,
                cuda: hardware.cuda,
            };
            let release = source::release(&self.0.http, engine, None, &target).await?;
            self.0.latest.lock().insert(engine, release.tag);
        }
        Ok(())
    }

    /// Starts updating every installed engine to its newest release. A build
    /// that does not start is discarded and the installed one kept.
    pub(crate) fn update(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<(w::LocalJob, impl Future<Output = ()> + Send + 'static)> {
        let (generation, cancel) = self.begin("checking for updates", shutdown)?;
        let job = self.job();
        let local = self.clone();
        let run = async move {
            let outcome: Result<()> = async {
                let hardware = local.hardware().await;
                let installed = local.0.installed.lock().engines.clone();
                for (engine, install) in installed {
                    let target = source::Target {
                        os: hardware.os.clone(),
                        arch: hardware.arch.clone(),
                        backend: install.backend,
                        cuda: hardware.cuda,
                    };
                    let release = source::release(&local.0.http, engine, None, &target).await?;
                    local.0.latest.lock().insert(engine, release.tag.clone());
                    if release.tag != install.tag {
                        local
                            .install_engine(
                                generation,
                                engine,
                                &target,
                                Some(&release.tag),
                                &cancel,
                            )
                            .await?;
                    }
                }
                Ok(())
            }
            .await;
            local.finish(generation, outcome.as_ref().err());
        };
        Ok((job, run))
    }

    /// Deletes an installed model and stops its server.
    pub(crate) async fn remove_model(&self, id: &str) -> Result<()> {
        if self.0.job.lock().running {
            bail!(ApiError(
                ErrorCode::Aborted,
                "wait for the running local runtime job"
            ));
        }
        self.0.servers.stop(|running| running.model == id).await;
        if self.0.installed.lock().models.remove(id).is_none() {
            return Err(missing("local model not installed"));
        }
        self.save()?;
        let dir = self.root().join("models").join(id);
        if catalog::spec(id).is_some() && dir.exists() {
            tokio::fs::remove_dir_all(dir).await?;
        }
        Ok(())
    }
}

/// Finds the server in an extracted release, puts the DLLs it needs beside it
/// and checks it starts on this machine.
async fn prepare_server(staging: &Path, engine: Engine, backend: Backend) -> Result<PathBuf> {
    let server =
        download::find_server(staging, engine).context("the release holds no server executable")?;
    // Windows looks for the CUDA runtime beside the executable.
    if let Some(bin) = server.parent()
        && bin != staging
    {
        for entry in std::fs::read_dir(staging)?.flatten() {
            let name = entry.file_name();
            if entry.file_type()?.is_file()
                && name
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".dll")
                && !bin.join(&name).exists()
            {
                std::fs::copy(entry.path(), bin.join(&name))?;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))?;
    }
    if matches!(engine, Engine::Llama | Engine::Speech) {
        probe_server(&server, engine, "--version")
            .await
            .ok_or(ApiError(
                ErrorCode::FailedPrecondition,
                "the downloaded server does not run on this machine",
            ))?;
        // ROCm and SYCL builds lean on runtimes outside the archive; one that
        // sees no GPU is useless here.
        if matches!(backend, Backend::Rocm | Backend::Sycl) {
            let report = probe_server(&server, engine, "--list-devices")
                .await
                .unwrap_or_default();
            if !sees_device(&report, backend) {
                bail!(NoDevice(backend));
            }
        }
    }
    Ok(server)
}

/// A downloaded build found no GPU of its backend on this machine.
#[derive(Debug)]
struct NoDevice(Backend);

impl std::fmt::Display for NoDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the {} build found no GPU", self.0.label())
    }
}

impl std::error::Error for NoDevice {}

/// Whether a `--list-devices` report names a device of `backend`.
fn sees_device(report: &str, backend: Backend) -> bool {
    let Some(prefix) = backend.device_prefix() else {
        return true;
    };
    report.lines().any(|line| {
        line.trim()
            .strip_prefix(prefix)
            .and_then(|rest| rest.split_once(": "))
            .is_some_and(|(index, _)| {
                !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())
            })
    })
}

fn job_message(job: &Job) -> w::LocalJob {
    w::LocalJob {
        id: job.id.clone(),
        stage: job.stage.clone(),
        done_bytes: job.done,
        total_bytes: job.total,
        running: job.running,
        error: job.error.clone(),
        ..Default::default()
    }
}

fn recommendation(plan: &recommend::Plan) -> w::LocalRecommendation {
    w::LocalRecommendation {
        backend: plan.backend.name().into(),
        backends: plan
            .backends
            .iter()
            .map(|backend| backend.name().into())
            .collect(),
        choices: plan
            .choices
            .iter()
            .flat_map(|choice| {
                roles_of(choice.purpose).iter().map(|role| w::LocalChoice {
                    role: (*role).into(),
                    model_id: choice.model.id.into(),
                    gpu: choice.gpu,
                    resident: choice.resident,
                    ..Default::default()
                })
            })
            .collect(),
        download_mb: plan.download_mb,
        notes: plan.notes.clone(),
        ..Default::default()
    }
}

fn prebuilt(engine: Engine, target: &source::Target) -> bool {
    // Every build names its assets the same way; stand-in names check the
    // platform without asking GitHub.
    let names = [
        "llama-b0-bin-win-cpu-x64.zip",
        "llama-b0-bin-win-cpu-arm64.zip",
        "llama-b0-bin-win-vulkan-x64.zip",
        "llama-b0-bin-win-vulkan-arm64.zip",
        "llama-b0-bin-win-cuda-12.4-x64.zip",
        "llama-b0-bin-win-cuda-13.5-x64.zip",
        "llama-b0-bin-win-rocm-10.0-x64.zip",
        "llama-b0-bin-win-sycl-x64.zip",
        "llama-b0-bin-ubuntu-x64.tar.gz",
        "llama-b0-bin-ubuntu-arm64.tar.gz",
        "llama-b0-bin-ubuntu-vulkan-x64.tar.gz",
        "llama-b0-bin-ubuntu-vulkan-arm64.tar.gz",
        "llama-b0-bin-ubuntu-cuda-12.8-x64.tar.gz",
        "llama-b0-bin-ubuntu-cuda-13.5-x64.tar.gz",
        "llama-b0-bin-ubuntu-rocm-10.0-x64.tar.gz",
        "llama-b0-bin-macos-arm64.tar.gz",
        "llama-b0-bin-macos-x64.tar.gz",
        "whisper-bin-x64.zip",
        "whisper-bin-win-cpu-arm64.zip",
        "whisper-bin-win-cuda-12.4.0-x64.zip",
        "whisper-bin-ubuntu-x64.tar.gz",
        "whisper-bin-ubuntu-arm64.tar.gz",
        "speech-0.12.0-windows-x64-vulkan.zip",
        "speech-0.12.0-linux-x64-vulkan.zip",
        "speech-0.12.0-linux-x64-cpu.zip",
        "speech-0.12.0-macos-arm64-metal.zip",
    ];
    source::select(engine, target, &names).is_some()
}

/// Whether `path` is an existing GGUF file.
fn is_gguf(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
}

/// The engine that serves `model`: its catalog entry's, or the one an
/// operator-supplied name resolves to, defaulting to whisper.cpp.
pub(crate) fn engine_for_model(model: &str) -> Engine {
    catalog::spec(model).map_or_else(
        || supervisor::resolve_custom_model(model).map_or(Engine::Whisper, |custom| custom.engine),
        |spec| spec.engine,
    )
}

/// The subcommand a combined executable needs to serve.
fn subcommand(program: &Path, engine: Engine) -> Option<&'static str> {
    let stem = program.file_stem()?.to_str()?;
    engine
        .combined()
        .filter(|(combined, _)| *combined == stem)
        .map(|(_, subcommand)| subcommand)
}

/// Runs the server with one informational flag.
async fn probe_server(program: &Path, engine: Engine, flag: &str) -> Option<String> {
    // speech.cpp answers its version without the serve subcommand.
    let subcommand = (engine != Engine::Speech)
        .then(|| subcommand(program, engine))
        .flatten();
    match subcommand {
        Some(subcommand) => hardware::probe(program, &[subcommand, flag]).await,
        None => hardware::probe(program, &[flag]).await,
    }
}

/// The operator's own server for `engine`, when an environment variable names
/// one. It must be an absolute path to an existing file.
fn external_server(engine: Engine) -> Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os(engine.override_var()).map(PathBuf::from) else {
        return Ok(None);
    };
    if !(path.is_absolute()
        && path
            .components()
            .all(|part| !matches!(part, std::path::Component::ParentDir))
        && path.is_file())
    {
        bail!(ApiError(
            ErrorCode::FailedPrecondition,
            "the configured local server is not an absolute file"
        ));
    }
    Ok(Some(path))
}

/// The model roles a local model use fills. These are what a local setup
/// assigns automatically; the quick reply role is opt-in, so it is not among
/// them.
pub(crate) fn roles_of(purpose: Use) -> &'static [Role] {
    match purpose {
        Use::Embedding => &[Role::Embedding],
        Use::Vision => &[Role::Perception],
        Use::Chat => &[Role::Dialogue, Role::Work, Role::Reflection],
        Use::Speech => &[Role::Transcription],
    }
}

/// The local model use behind a requested role.
fn purpose_of(role: Role) -> Option<Use> {
    if role == Role::Perception {
        return Some(Use::Vision);
    }
    match role.kind()? {
        ModelKind::Language => Some(Use::Chat),
        ModelKind::Embedding => Some(Use::Embedding),
        ModelKind::Transcription => Some(Use::Speech),
        ModelKind::Synthesis => None,
    }
}

/// Applies a finished setup on the actor: the managed connection, and the
/// companion's roles when one was named. A setup that was cancelled or
/// replaced while it downloaded changes nothing.
pub(crate) async fn apply(actor: &mut crate::actor::Actor, applied: Applied) -> Result<()> {
    let local = actor.models.local.clone();
    if !local.current(applied.generation) {
        return Err(crate::error::conflict(
            "local setup was cancelled or replaced",
        ));
    }
    let outcome = async {
        let existing = {
            let mut db = actor.db.acquire().await?;
            crate::store::get::<w::Connection>(&mut db, "connection", CONNECTION_ID).await?
        };
        if existing.is_none_or(|existing| !existing.enabled || existing.endpoint != ENDPOINT) {
            actor
                .put_connection(w::ConnectionChange {
                    connection: Some(connection()).into(),
                    ..Default::default()
                })
                .await?;
        }
        if !applied.companion_id.is_empty() {
            let mut companion = actor.companion(&applied.companion_id).await?;
            assign(&mut companion.models, &applied.choices);
            actor
                .put_companion(w::CompanionChange {
                    companion: Some(companion).into(),
                    ..Default::default()
                })
                .await?;
        }
        Ok(())
    }
    .await;
    local.finish(applied.generation, outcome.as_ref().err());
    outcome
}

/// The managed connection the setup creates.
pub(crate) fn connection() -> w::Connection {
    w::Connection {
        id: CONNECTION_ID.into(),
        name: "ローカル（ene 管理）".into(),
        kind: w::ProviderKind::Model.into(),
        adapter: ADAPTER.into(),
        endpoint: ENDPOINT.into(),
        enabled: true,
        ..Default::default()
    }
}

/// The selections a finished setup gives a companion, replacing those of the
/// same roles and keeping the rest.
pub(crate) fn assign(models: &mut Vec<w::ModelSelection>, choices: &[(Use, &'static Spec)]) {
    for (purpose, spec) in choices {
        for role in roles_of(*purpose) {
            models.retain(|model| model.role != *role);
            models.push(w::ModelSelection {
                role: (*role).into(),
                connection_id: CONNECTION_ID.into(),
                model: spec.id.into(),
                dimensions: if *purpose == Use::Embedding {
                    spec.dimensions
                } else {
                    0
                },
                image_input: (*purpose == Use::Vision).then_some(true),
                ..Default::default()
            });
        }
    }
}

#[cfg(test)]
mod end_to_end;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setup_assigns_each_role_once_and_keeps_the_others() {
        let mut models = vec![
            w::ModelSelection {
                role: Role::Dialogue.into(),
                connection_id: "cloud".into(),
                model: "big".into(),
                ..Default::default()
            },
            w::ModelSelection {
                role: Role::Synthesis.into(),
                connection_id: "voicevox".into(),
                model: "3".into(),
                ..Default::default()
            },
        ];
        let embedding = catalog::spec("embeddinggemma-2").expect("catalog");
        let vision = catalog::spec("qwen3.5-0.8b").expect("catalog");
        assign(
            &mut models,
            &[(Use::Embedding, embedding), (Use::Vision, vision)],
        );
        assert_eq!(models.len(), 4);
        let find = |role: Role| {
            models
                .iter()
                .find(|model| model.role == role)
                .expect("role")
        };
        assert_eq!(find(Role::Dialogue).connection_id, "cloud");
        assert_eq!(find(Role::Embedding).dimensions, 768);
        assert_eq!(find(Role::Perception).image_input, Some(true));
        assert_eq!(find(Role::Perception).connection_id, CONNECTION_ID);
    }

    #[test]
    fn every_platform_with_a_published_build_is_recognized() {
        let target = |os: &str, arch: &str, backend| source::Target {
            os: os.into(),
            arch: arch.into(),
            backend,
            cuda: Some((13, 0)),
        };
        for (engine, os, arch, backend) in [
            (Engine::Llama, "linux", "x86_64", Backend::Vulkan),
            (Engine::Llama, "linux", "x86_64", Backend::Cuda),
            (Engine::Llama, "windows", "x86_64", Backend::Cuda),
            (Engine::Llama, "windows", "x86_64", Backend::Rocm),
            (Engine::Llama, "windows", "x86_64", Backend::Sycl),
            (Engine::Llama, "linux", "x86_64", Backend::Rocm),
            (Engine::Llama, "windows", "aarch64", Backend::Cpu),
            (Engine::Llama, "macos", "aarch64", Backend::Metal),
            (Engine::Whisper, "windows", "x86_64", Backend::Cuda),
            (Engine::Whisper, "windows", "x86_64", Backend::Cpu),
            (Engine::Whisper, "linux", "x86_64", Backend::Cpu),
            (Engine::Speech, "windows", "x86_64", Backend::Vulkan),
            (Engine::Speech, "linux", "x86_64", Backend::Vulkan),
            (Engine::Speech, "linux", "x86_64", Backend::Cpu),
            (Engine::Speech, "macos", "aarch64", Backend::Metal),
        ] {
            assert!(
                prebuilt(engine, &target(os, arch, backend)),
                "{engine:?} {os} {arch} {backend:?}"
            );
        }
        assert!(!prebuilt(
            Engine::Whisper,
            &target("macos", "aarch64", Backend::Cpu)
        ));
        assert!(!prebuilt(
            Engine::Speech,
            &target("macos", "x86_64", Backend::Cpu)
        ));
        let linux = Hardware {
            os: "linux".into(),
            ..Hardware::default()
        };
        assert_eq!(
            engine_backend(Engine::Whisper, &linux, Backend::Cuda),
            Backend::Cpu
        );
    }

    #[test]
    fn every_model_names_the_engine_that_serves_it() {
        let catalog_speech = catalog::spec("parakeet-tdt-ctc-0.6b-ja-dialogue")
            .expect("catalog")
            .engine;
        assert_eq!(catalog_speech, Engine::Speech);
        assert_eq!(
            engine_for_model("parakeet-tdt-ctc-0.6b-ja-dialogue"),
            Engine::Speech
        );
        assert_eq!(engine_for_model("qwen3-asr-0.6b"), Engine::Llama);
        assert_eq!(engine_for_model("whisper-small"), Engine::Whisper);
        assert_eq!(engine_for_model("speech:reazonspeech-v2"), Engine::Speech);
        assert_eq!(engine_for_model("llama:/m/w.gguf"), Engine::Llama);
        assert_eq!(engine_for_model("whisper:/m/s.bin"), Engine::Whisper);
        assert_eq!(engine_for_model("/m/w.gguf"), Engine::Llama);
        assert_eq!(engine_for_model("/m/s.bin"), Engine::Whisper);
        // An unknown name defaults to the engine every platform runs.
        assert_eq!(engine_for_model("no-such-model"), Engine::Whisper);
    }

    #[test]
    fn a_build_must_see_a_gpu_of_its_own_backend() {
        let report = "ggml_cuda_init: found 1 ROCm devices\nAvailable devices:\n  ROCm0: AMD Radeon RX 7900 XTX (24560 MiB, 24000 MiB free)\n";
        assert!(sees_device(report, Backend::Rocm));
        assert!(!sees_device(report, Backend::Sycl));
        assert!(!sees_device("Available devices:\n", Backend::Rocm));
        assert!(sees_device("", Backend::Cpu));
        let error = anyhow::Error::new(NoDevice(Backend::Sycl));
        assert!(error.downcast_ref::<NoDevice>().is_some());
    }

    #[test]
    fn a_combined_executable_is_recognized_by_its_name() {
        assert_eq!(
            subcommand(Path::new("/r/llama"), Engine::Llama),
            Some("serve")
        );
        assert_eq!(
            subcommand(Path::new("/r/llama-server"), Engine::Llama),
            None
        );
        assert_eq!(subcommand(Path::new("/r/llama"), Engine::Whisper), None);
        assert_eq!(
            subcommand(Path::new("/r/speech"), Engine::Speech),
            Some("serve")
        );
        assert_eq!(
            subcommand(Path::new("/r/speech-server"), Engine::Speech),
            None
        );
    }
}
