//! Installing engines and models: one cancellable job at a time, which records
//! how it ended.

use super::{
    Local,
    catalog::{self, Engine, MODELS, Spec, Use},
    machine::{self, MIB},
};
use crate::error::{Reason, Rejected, invalid, missing, reject};
use anyhow::{Result, bail};
use ene_rpc::{self as w, install_progress::Step, model_selection::Role};
use ene_sidecar::{
    download::{self, Failure},
    staged,
};
use std::io;
use tokio_util::sync::CancellationToken;

/// Disk space an install leaves free beside what it downloads.
const DISK_RESERVE_MB: u64 = 512;

/// The running change of what is installed, or how the last one ended.
#[derive(Default)]
pub(super) struct Job {
    /// The model being installed; `None` while the engines update or a model goes.
    model: Option<&'static Spec>,
    step: Step,
    /// Bytes downloaded in this step, and how many it takes.
    done: u64,
    total: u64,
    /// Why it failed, when it did.
    failure: Option<Reason>,
    /// Cancels the job; present only while it runs.
    cancel: Option<CancellationToken>,
}

/// The exclusive right to change what is installed, held by the running job.
/// Dropping it frees the job slot, however the job ended.
struct Claim {
    local: Local,
    cancel: CancellationToken,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.local.0.job.lock().cancel = None;
    }
}

impl Local {
    /// Claims the single job slot to install `model`, or for another change.
    fn claim(&self, model: Option<&'static Spec>, shutdown: &CancellationToken) -> Result<Claim> {
        let mut job = self.0.job.lock();
        if job.cancel.is_some() {
            bail!(reject(Reason::Busy));
        }
        let cancel = shutdown.child_token();
        *job = Job {
            model,
            step: Step::Preparing,
            cancel: Some(cancel.clone()),
            ..Job::default()
        };
        Ok(Claim {
            local: self.clone(),
            cancel,
        })
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = &self.0.job.lock().cancel {
            cancel.cancel();
        }
    }

    /// Where the install of `spec` stands.
    pub(super) fn install_state(&self, spec: &Spec, recommended: bool) -> w::InstallState {
        let job = self.0.job.lock();
        let own = (job.model == Some(spec)).then_some(&*job);
        let running = own.filter(|job| job.cancel.is_some());
        w::InstallState {
            size_mb: spec.download_mb(),
            recommended,
            installed: self.installed(spec),
            running: running
                .map(|job| w::InstallProgress {
                    step: job.step.into(),
                    done_mb: job.done / MIB,
                    total_mb: job.total / MIB,
                    ..Default::default()
                })
                .into(),
            failure: own.and_then(|job| job.failure).map(Into::into),
            ..Default::default()
        }
    }

    /// Starts installing `model` for `role` and returns at once; the future runs
    /// the download to its end, and says whether the model is ready then.
    pub(crate) fn setup(
        &self,
        role: Role,
        model: &str,
        shutdown: &CancellationToken,
    ) -> Result<impl Future<Output = bool> + Send + 'static> {
        let spec = catalog::spec(model).ok_or_else(|| missing("unknown local model"))?;
        let purpose = Use::of(role).ok_or_else(|| invalid("role cannot run locally"))?;
        if !spec.serves(purpose) {
            return Err(invalid("local model cannot serve this role"));
        }
        let claim = self.claim(Some(spec), shutdown)?;
        Ok(async move {
            let outcome = claim.install(spec, purpose).await;
            let ready = outcome.is_ok();
            claim.finish(outcome);
            ready
        })
    }

    /// Brings the engines that are installed to the builds this version of the
    /// host names. The old ones serve until the new ones are there.
    pub(crate) async fn update_engines(self, shutdown: CancellationToken) {
        let Ok(claim) = self.claim(None, &shutdown) else {
            return;
        };
        for engine in Engine::ALL {
            if self.engine_dir(engine).is_some()
                && let Err(error) = claim.install_engine(engine).await
            {
                return claim.finish(Err(error));
            }
        }
    }

    /// Deletes an installed model, and its engine when no other model needs it.
    pub(crate) async fn remove_model(&self, id: &str) -> Result<()> {
        // No install may find the engine here and lose it while it downloads.
        let _claim = self.claim(None, &CancellationToken::new())?;
        let spec = catalog::spec(id)
            .filter(|spec| self.installed(spec))
            .ok_or_else(|| missing("local model not installed"))?;
        self.0.servers.stop(|running| running == spec).await;
        staged::remove(self.model_dir(spec)).await?;
        let needed = MODELS
            .iter()
            .any(|other| other != spec && other.engine == spec.engine && self.installed(other));
        if !needed {
            staged::remove(self.engine_home(spec.engine)).await?;
        }
        Ok(())
    }
}

/// Whether the system found no room for a file, whoever was writing it.
fn disk_full(cause: &(dyn std::error::Error + 'static)) -> bool {
    let error = cause.downcast_ref::<io::Error>();
    error.is_some_and(|error| error.kind() == io::ErrorKind::StorageFull)
}

impl Claim {
    fn step(&self, step: Step, total: u64) {
        let mut job = self.local.0.job.lock();
        job.step = step;
        job.done = 0;
        job.total = total;
    }

    /// Runs a part of the job until it is done or the job is cancelled.
    async fn run<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let done = self.cancel.run_until_cancelled(work).await;
        done.unwrap_or_else(|| Err(reject(Reason::Cancelled)))
    }

    /// Records how the job ended and frees the slot.
    fn finish(self, outcome: Result<()>) {
        let Err(error) = outcome else { return };
        let rejected = error.downcast_ref().map(|Rejected(reason)| *reason);
        let why = rejected.unwrap_or_else(|| match error.downcast_ref() {
            Some(Failure::Unreachable) => Reason::DownloadUnreachable,
            Some(Failure::Mismatch) => Reason::ChecksumMismatch,
            None if error.chain().any(disk_full) => Reason::DiskFull,
            None => Reason::InstallFailed,
        });
        self.local.0.job.lock().failure = Some(why);
        tracing::warn!("local runtime job failed: {error:#}");
    }

    async fn install(&self, spec: &'static Spec, purpose: Use) -> Result<()> {
        let local = &self.local;
        let free = machine::free_disk_mb(local.root());
        if free.is_some_and(|free| free < spec.download_mb() + DISK_RESERVE_MB) {
            bail!(reject(Reason::DiskFull));
        }
        self.install_engine(spec.engine).await?;
        self.step(Step::DownloadingModel, catalog::size(spec.files));
        let mut before = 0;
        for file in spec.files {
            let progress = |done| local.0.job.lock().done = before + done;
            self.run(file.fetch(&local.model_dir(spec), progress))
                .await?;
            before += file.size;
        }
        self.step(Step::Starting, 0);
        self.run(local.ensure(spec, purpose)).await?;
        Ok(())
    }

    /// Makes sure `engine` has a build this machine runs, the first of them that
    /// starts here.
    async fn install_engine(&self, engine: Engine) -> Result<()> {
        let local = &self.local;
        if local.0.own.contains_key(&engine) {
            return Ok(());
        }
        let home = local.engine_home(engine);
        let machine = local.machine().await;
        let builds: Vec<_> = catalog::builds(engine, machine).collect();
        if builds.iter().any(|build| home.join(build.name).is_dir()) {
            return Ok(());
        }
        for build in builds {
            let total = catalog::size(build.files);
            self.step(Step::DownloadingEngine, total);
            let progress = |done| {
                let mut job = local.0.job.lock();
                job.done = done;
                if done == total {
                    job.step = Step::UnpackingEngine;
                }
            };
            let dir = home.join(build.name);
            self.run(download::install(build.files, &dir, progress))
                .await?;
            if local.starts(engine, &dir).await {
                local.0.servers.stop(|spec| spec.engine == engine).await;
                return download::keep_only(&dir).await;
            }
            staged::remove(dir).await?;
        }
        // The detail stays in the log: the client shows its own words.
        let profile = engine.profile();
        Err(reject(Reason::NoPrebuiltServer).context(format!(
            "{} has no prebuilt server that runs here; set {} to one",
            profile.name, profile.override_var
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use std::{collections::BTreeMap, path::Path};

    fn local(folder: &Path) -> Result<Local> {
        Local::new(folder.to_owned(), BTreeMap::new())
    }

    fn state(local: &Local, spec: &'static Spec) -> w::InstallState {
        local.install_state(spec, false)
    }

    #[tokio::test]
    async fn a_setup_job_refuses_a_second_one_and_frees_its_slot_when_it_ends() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let local = local(folder.path())?;
        let shutdown = CancellationToken::new();
        let spec = catalog::spec("embeddinggemma-2").context("catalog")?;
        let claim = local.claim(Some(spec), &shutdown)?;
        claim.step(Step::DownloadingModel, 5 * MIB);
        assert!(local.claim(Some(spec), &shutdown).is_err());
        let running = state(&local, spec).running;
        assert_eq!(running.step, Step::DownloadingModel);
        assert_eq!(running.total_mb, 5);

        local.cancel();
        let stopped = claim.run(std::future::pending::<Result<()>>()).await;
        claim.finish(stopped);
        let ended = state(&local, spec);
        assert!(ended.running.is_unset() && !ended.installed);
        assert_eq!(ended.failure, Some(Reason::Cancelled.into()));

        // A job that vanished without a word frees the slot as well.
        drop(local.claim(Some(spec), &shutdown)?);
        assert_eq!(state(&local, spec).failure, None);
        assert!(local.claim(Some(spec), &shutdown).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_job_says_why_it_failed() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let local = local(folder.path())?;
        let spec = catalog::spec("embeddinggemma-2").context("catalog")?;
        let cases = [
            (reject(Reason::DiskFull), Reason::DiskFull),
            (Failure::Mismatch.into(), Reason::ChecksumMismatch),
            (
                io::Error::from(io::ErrorKind::StorageFull).into(),
                Reason::DiskFull,
            ),
            // One with no reason of its own never sends its text to the client.
            (anyhow::anyhow!("disk went away"), Reason::InstallFailed),
        ];
        for (failure, reason) in cases {
            local
                .claim(Some(spec), &CancellationToken::new())?
                .finish(Err(failure.context("while unpacking")));
            assert_eq!(state(&local, spec).failure, Some(reason.into()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn removing_the_last_model_of_an_engine_removes_the_engine() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let local = local(folder.path())?;
        let engine = local.engine_home(Engine::Llama).join("b1-cpu");
        // A download that stopped is no installed build.
        std::fs::create_dir_all(engine.with_extension("part"))?;
        assert!(local.engine_dir(Engine::Llama).is_none());
        std::fs::create_dir_all(&engine)?;
        let ids = ["embeddinggemma-2", "qwen3-embedding-0.6b"];
        for id in ids {
            let spec = catalog::spec(id).context("catalog")?;
            std::fs::create_dir_all(local.model_dir(spec))?;
            for file in local.model_files(spec)? {
                std::fs::write(file, b"weights")?;
            }
            assert!(local.installed(spec), "{id}");
        }
        local.remove_model(ids[0]).await?;
        assert!(engine.exists(), "another model still needs it");
        assert!(local.remove_model(ids[0]).await.is_err());
        local.remove_model(ids[1]).await?;
        assert!(local.engine_dir(Engine::Llama).is_none());
        Ok(())
    }
}
