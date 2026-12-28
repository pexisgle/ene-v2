//! The local inference runtime the host manages itself.
//!
//! The host downloads prebuilt llama.cpp, whisper.cpp, speech.cpp and VOICEVOX
//! servers that suit the machine, verifies them against the SHA-256 its catalog
//! names, and runs one server per model as a contained child on a loopback
//! port. A connection with the `local` adapter reaches them like any other
//! provider. What is installed is what is on disk: a download takes its final
//! name only once it is complete and verified.

mod budget;
pub(crate) mod catalog;
mod install;
mod machine;
mod supervisor;

use crate::error::{ApiError, invalid};
use anyhow::{Result, bail};
use budget::Budget;
use catalog::{Engine, Spec, Use};
use connectrpc::ErrorCode;
use ene_rpc::{self as w, ResourceLevel, model_selection::Role};
use machine::Machine;
use parking_lot::Mutex;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::OnceCell;

pub(crate) use supervisor::{Endpoint, Lease};

/// The id of the managed connection. The real port changes with every start, so
/// it is never part of the connection: vectors and credentials bound to the
/// connection survive restarts.
pub(crate) const CONNECTION_ID: &str = "ene-local";
/// What a person calls it.
pub(crate) const CONNECTION_NAME: &str = "この PC（ene 管理）";
pub(crate) const ADAPTER: &str = "local";

#[derive(Clone)]
pub(crate) struct Local(Arc<Inner>);

struct Inner {
    root: PathBuf,
    /// The servers the operator runs instead of the ones the host installs.
    own: BTreeMap<Engine, PathBuf>,
    /// How much of the machine the models may use.
    level: Mutex<ResourceLevel>,
    job: Mutex<install::Job>,
    /// What this machine can run, once it was looked at.
    machine: OnceCell<Machine>,
    servers: supervisor::Supervisor,
}

impl Local {
    /// The runtime kept under `root`, with the servers the operator runs instead
    /// of the ones it installs.
    pub(crate) fn new(root: PathBuf, own: BTreeMap<Engine, PathBuf>) -> Result<Self> {
        Ok(Self(Arc::new(Inner {
            root,
            own,
            level: Mutex::default(),
            job: Mutex::default(),
            machine: OnceCell::new(),
            servers: supervisor::Supervisor::new()?,
        })))
    }

    fn root(&self) -> &Path {
        &self.0.root
    }

    /// Where the build of `engine` is kept, in one folder called by its name.
    fn engine_home(&self, engine: Engine) -> PathBuf {
        self.root().join("runtimes").join(engine.profile().name)
    }

    /// The folder of the build of `engine` that is installed.
    fn engine_dir(&self, engine: Engine) -> Option<PathBuf> {
        std::fs::read_dir(self.engine_home(engine))
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_none_or(|kind| kind != "part"))
    }

    fn model_dir(&self, spec: &Spec) -> PathBuf {
        self.root().join("models").join(spec.id)
    }

    /// The files of `spec`, in the order the catalog lists them.
    fn model_files(&self, spec: &Spec) -> Result<Vec<PathBuf>> {
        let dir = self.model_dir(spec);
        let files = spec.files.iter();
        files.map(|file| Ok(dir.join(file.name()?))).collect()
    }

    /// Whether `spec` can be started: its engine and every file are there.
    fn installed(&self, spec: &Spec) -> bool {
        (self.0.own.contains_key(&spec.engine) || self.engine_dir(spec.engine).is_some())
            && self
                .model_files(spec)
                .is_ok_and(|files| files.iter().all(|file| file.is_file()))
    }

    /// The server to run for `engine`, the operator's or the installed one, and
    /// whether it can use a GPU. One the catalog does not know is taken to.
    fn server(&self, engine: Engine) -> Result<(PathBuf, bool)> {
        if let Some(own) = self.0.own.get(&engine) {
            return Ok((own.clone(), true));
        }
        let dir = self.engine_dir(engine).ok_or(NOT_INSTALLED)?;
        let program = find_server(engine, &dir).ok_or(NOT_INSTALLED)?;
        let build = catalog::BUILDS
            .iter()
            .find(|build| build.engine == engine && dir.ends_with(build.name));
        Ok((program, build.is_none_or(|build| build.gpu.is_some())))
    }

    /// Whether the server of `engine` in `dir` starts on this machine.
    async fn starts(&self, engine: Engine, dir: &Path) -> bool {
        let Some(program) = find_server(engine, dir) else {
            return false;
        };
        let version = engine.profile().version;
        if version.is_empty() {
            return true;
        }
        let mut command = supervisor::command(&program);
        command.args(version);
        machine::answer(command).await.is_some()
    }

    /// Starts the server of the model `id` for `role` when it is not running, and
    /// returns where it listens.
    pub(crate) async fn serve(&self, id: &str, role: Role) -> Result<Endpoint> {
        let spec = catalog::spec(id).ok_or_else(|| invalid("unknown local model"))?;
        let purpose = Use::of(role).ok_or_else(|| invalid("role cannot run locally"))?;
        self.ensure(spec, purpose).await
    }

    async fn ensure(&self, spec: &'static Spec, purpose: Use) -> Result<Endpoint> {
        if !self.installed(spec) {
            bail!(NOT_INSTALLED);
        }
        let budget = Budget::of(self.machine().await, self.level());
        let resident = purpose.resident();
        let (program, takes_gpu) = self.server(spec.engine)?;
        let launch = supervisor::Launch {
            spec,
            program,
            files: self.model_files(spec)?,
            gpu: takes_gpu && spec.memory_mb <= budget.allowance(resident).gpu_mb,
            resident,
            budget,
        };
        self.0.servers.ensure(launch).await
    }

    /// Stops servers nobody used for a while.
    pub(crate) async fn reap(&self) {
        self.0.servers.reap().await;
    }

    pub(crate) async fn stop_all(&self) {
        self.0.servers.stop(|_| true).await;
    }

    fn level(&self) -> ResourceLevel {
        *self.0.level.lock()
    }

    /// Holds the models to `level` from now on. The servers that run under another
    /// one stop, and start under this one when they are next used.
    pub(crate) async fn limit(&self, level: ResourceLevel) {
        if std::mem::replace(&mut *self.0.level.lock(), level) != level {
            self.stop_all().await;
        }
    }

    async fn machine(&self) -> &Machine {
        self.0.machine.get_or_init(Machine::look).await
    }

    /// The catalog models that serve `role`, each with where its install
    /// stands and whether this machine is recommended to run it.
    pub(crate) async fn models(&self, role: Role) -> Vec<w::ModelInfo> {
        let Some(purpose) = Use::of(role) else {
            return Vec::new();
        };
        let recommended = catalog::recommended(self.machine().await, self.level(), purpose);
        catalog::MODELS
            .iter()
            .filter(|spec| spec.serves(purpose))
            .map(|spec| w::ModelInfo {
                id: spec.id.into(),
                label: spec.label.into(),
                install: Some(self.install_state(spec, recommended == Some(spec))).into(),
                license: spec.license.name.into(),
                license_url: spec.license.url.into(),
                ..Default::default()
            })
            .collect()
    }
}

const NOT_INSTALLED: ApiError = ApiError(
    ErrorCode::FailedPrecondition,
    Cow::Borrowed("local model is not installed"),
);

/// The executable of `engine` in `dir` or a folder of it, as `bin`.
fn find_server(engine: Engine, dir: &Path) -> Option<PathBuf> {
    let name = format!(
        "{}{}",
        engine.profile().program,
        std::env::consts::EXE_SUFFIX
    );
    let files = walkdir::WalkDir::new(dir).max_depth(2).into_iter();
    files
        .flatten()
        .find(|file| file.file_type().is_file() && file.file_name() == name.as_str())
        .map(walkdir::DirEntry::into_path)
}

/// The connection to the host's own runtime, present from the start. It reaches
/// no address of its own: every engine is reached on the port it starts.
pub(crate) fn connection() -> w::Connection {
    w::Connection {
        id: CONNECTION_ID.into(),
        name: CONNECTION_NAME.into(),
        enabled: true,
        target: Some(
            w::ModelProvider {
                adapter: ADAPTER.into(),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    }
}

#[cfg(all(test, unix))]
mod end_to_end;
