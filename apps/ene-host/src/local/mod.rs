//! The local inference runtime the host manages itself.
//!
//! The host downloads prebuilt llama.cpp and whisper.cpp servers that suit the
//! machine, verifies them against their published SHA-256, and runs one server
//! per model as a contained child on a loopback port with a fresh API key. A
//! connection with the `local` adapter reaches them through the ordinary
//! OpenAI-compatible path. Downloads, installs and updates run as one
//! cancellable job at a time; the actor applies their result only while the
//! job is still the current one.
pub(crate) mod catalog;
mod download;
pub(crate) mod hardware;
pub(crate) mod recommend;
mod source;
mod supervisor;

use crate::error::{ApiError, invalid, missing};
use anyhow::{Context as _, Result, bail};
use catalog::{Engine, Spec, Use};
use connectrpc::ErrorCode;
use ene_rpc::{self as w, model_selection::Role};
use hardware::{Backend, Hardware};
use parking_lot::Mutex;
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

/// How long an unused server keeps its model loaded.
const IDLE: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Installed {
    #[serde(default)]
    engines: BTreeMap<Engine, EngineInstall>,
    #[serde(default)]
    models: BTreeMap<String, ModelInstall>,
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
    /// Offload to the GPU.
    gpu: bool,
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
            .filter(|spec| role.is_none_or(|role| uses_of(role).iter().any(|u| spec.serves(*u))))
            .map(|spec| spec.id.to_owned())
            .collect()
    }

    /// Starts the server for `model` when it is not running and returns where
    /// it listens.
    pub(crate) async fn ensure(&self, model: &str, cancel: &CancellationToken) -> Result<Endpoint> {
        let spec = catalog::spec(model).ok_or_else(|| invalid("unknown local model"))?;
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
        let budget = self.budget_mb();
        self.0
            .servers
            .ensure(
                supervisor::Launch {
                    spec,
                    program,
                    files,
                    gpu: install.gpu,
                    budget_mb: budget,
                },
                cancel,
            )
            .await
    }

    /// Stops servers nobody used for a while.
    pub(crate) async fn reap(&self) {
        self.0.servers.reap(IDLE).await;
    }

    pub(crate) async fn stop_all(&self) {
        self.0.servers.stop(|_| true).await;
    }

    fn budget_mb(&self) -> u64 {
        self.0.hardware.lock().as_ref().map_or(0, |hardware| {
            let gpu = hardware
                .gpus
                .iter()
                .map(|gpu| gpu.memory_mb)
                .max()
                .unwrap_or(0);
            (hardware.memory_mb / 2).max(1024) + gpu
        })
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
            && let Some(report) = hardware::probe(&program, &["--list-devices"]).await
        {
            hardware.refine(hardware::parse_devices(&report));
        }
        *self.0.hardware.lock() = Some(hardware.clone());
        hardware
    }

    /// Everything the settings page shows.
    pub(crate) async fn status(&self) -> w::LocalRuntime {
        let hardware = self.hardware().await;
        let plan = recommend::plan(
            &hardware,
            &[Use::Embedding, Use::Vision, Use::Chat, Use::Speech],
            &[],
        );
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
                        || prebuilt(engine, &target(plan.backend)),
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
                        ..Default::default()
                    })
                    .collect(),
                vulkan: hardware.vulkan,
                cuda: hardware.cuda.unwrap_or(0),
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
                    download_mb: spec.download_mb,
                    memory_mb: spec.memory_mb,
                    license: spec.license.into(),
                    license_url: spec.license_url.into(),
                    installed: installed.models.contains_key(spec.id),
                    embedding_dimensions: spec.dimensions,
                    image_input: spec.projector.is_some(),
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
            ..Default::default()
        }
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
        let mut plan = recommend::plan(&hardware, wanted, forced);
        if let Some(backend) = backend {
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
            let target = match engine {
                // whisper.cpp ships CPU and cuBLAS builds only.
                Engine::Whisper if target.backend != Backend::Cuda => source::Target {
                    backend: Backend::Cpu,
                    ..target.clone()
                },
                _ => target.clone(),
            };
            if current.is_some_and(|install| install.backend == target.backend) {
                continue;
            }
            if !prebuilt(engine, &target) {
                bail!(ApiError(
                    ErrorCode::FailedPrecondition,
                    "no prebuilt server for this platform; set ENE_HOST_LLAMA_SERVER or ENE_HOST_WHISPER_SERVER"
                ));
            }
            self.install_engine(generation, engine, &target, None, cancel)
                .await?;
        }
        let mut seen = Vec::new();
        for choice in &plan.choices {
            if seen.contains(&choice.model.id) {
                continue;
            }
            seen.push(choice.model.id);
            self.install_model(generation, choice.model, choice.gpu, cancel)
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
        let server = prepare_server(&staging, engine).await?;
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
        self.0.servers.stop(|spec| spec.engine == engine).await;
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
        gpu: bool,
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
        self.0.servers.stop(|running| running.id == spec.id).await;
        self.0
            .installed
            .lock()
            .models
            .insert(spec.id.to_owned(), ModelInstall { files, gpu });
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
        self.0.servers.stop(|spec| spec.id == id).await;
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
async fn prepare_server(staging: &Path, engine: Engine) -> Result<PathBuf> {
    let server = download::find_executable(staging, engine.server())
        .context("the release holds no server executable")?;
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
    if engine == Engine::Llama {
        hardware::probe(&server, &["--version"])
            .await
            .ok_or(ApiError(
                ErrorCode::FailedPrecondition,
                "the downloaded server does not run on this machine",
            ))?;
    }
    Ok(server)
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
        choices: plan
            .choices
            .iter()
            .flat_map(|choice| {
                roles_of(choice.purpose).iter().map(|role| w::LocalChoice {
                    role: (*role).into(),
                    model_id: choice.model.id.into(),
                    gpu: choice.gpu,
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
    // Every release names its assets the same way; a stand-in tag checks the
    // platform without asking GitHub.
    let names = [
        "llama-b0-bin-win-cpu-x64.zip",
        "llama-b0-bin-win-cpu-arm64.zip",
        "llama-b0-bin-win-vulkan-x64.zip",
        "llama-b0-bin-win-cuda-12.4-x64.zip",
        "llama-b0-bin-win-cuda-13.1-x64.zip",
        "llama-b0-bin-ubuntu-x64.tar.gz",
        "llama-b0-bin-ubuntu-arm64.tar.gz",
        "llama-b0-bin-ubuntu-vulkan-x64.tar.gz",
        "llama-b0-bin-macos-arm64.tar.gz",
        "llama-b0-bin-macos-x64.tar.gz",
        "whisper-bin-x64.zip",
        "whisper-cublas-12.4.0-bin-x64.zip",
    ];
    let target = match engine {
        Engine::Whisper if target.backend != Backend::Cuda => source::Target {
            backend: Backend::Cpu,
            ..target.clone()
        },
        _ => target.clone(),
    };
    source::select(engine, &target, &names).is_some()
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

/// The model roles a local model use fills.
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
    match role {
        Role::Embedding => Some(Use::Embedding),
        Role::Perception => Some(Use::Vision),
        Role::Dialogue | Role::Work | Role::Reflection | Role::Policy => Some(Use::Chat),
        Role::Transcription => Some(Use::Speech),
        Role::Unspecified | Role::Synthesis => None,
    }
}

/// The local model uses that can fill `role`.
fn uses_of(role: Role) -> Vec<Use> {
    purpose_of(role).into_iter().collect()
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
        let embedding = catalog::spec("embeddinggemma-300m").expect("catalog");
        let vision = catalog::spec("gemma-3-4b").expect("catalog");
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
            cuda: Some(12),
        };
        assert!(prebuilt(
            Engine::Llama,
            &target("linux", "x86_64", Backend::Vulkan)
        ));
        assert!(prebuilt(
            Engine::Llama,
            &target("windows", "x86_64", Backend::Cuda)
        ));
        assert!(prebuilt(
            Engine::Llama,
            &target("macos", "aarch64", Backend::Metal)
        ));
        assert!(prebuilt(
            Engine::Whisper,
            &target("windows", "x86_64", Backend::Vulkan)
        ));
        assert!(!prebuilt(
            Engine::Whisper,
            &target("linux", "x86_64", Backend::Cpu)
        ));
    }
}
