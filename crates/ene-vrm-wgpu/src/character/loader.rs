use crate::asset::{Clip, Model};
use anyhow::{Context, Result};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
};

pub(super) type Load<T> = mpsc::Receiver<Result<T>>;
type Job = Box<dyn FnOnce() + Send>;

#[derive(Debug)]
pub struct Loader(mpsc::SyncSender<Job>);

impl Loader {
    pub fn new() -> std::io::Result<Self> {
        // The receiver cannot be shared without a lock, so the two workers
        // take turns waiting for the next job and drop the guard before they
        // decode one.
        let (jobs, queue) = mpsc::sync_channel::<Job>(64);
        let queue = Arc::new(Mutex::new(queue));
        for _ in 0..2 {
            let queue = Arc::clone(&queue);
            thread::Builder::new()
                .name("avatar-assets".into())
                .spawn(move || {
                    loop {
                        let job = {
                            let queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
                            queue.recv()
                        };
                        let Ok(job) = job else { break };
                        job();
                    }
                })?;
        }
        Ok(Self(jobs))
    }

    pub(super) fn model(&self, path: PathBuf) -> Result<Load<Model>> {
        self.start(move || Model::load(&path))
    }

    pub(super) fn prop(&self, path: PathBuf) -> Result<Load<Model>> {
        self.start(move || Model::load_prop(&path))
    }

    pub(super) fn motion(&self, path: PathBuf) -> Result<Load<Arc<Clip>>> {
        self.start(move || Clip::load(&path).map(Arc::new))
    }

    fn start<T: Send + 'static>(
        &self,
        load: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Load<T>> {
        let (result, loaded) = mpsc::sync_channel(1);
        self.0
            .try_send(Box::new(move || {
                let loaded = catch_unwind(AssertUnwindSafe(load))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("avatar asset could not be decoded")));
                // A dropped receiver means the character is gone, and the
                // decoded asset is no longer wanted.
                let _closed = result.send(loaded);
            }))
            .map_err(|_| anyhow::anyhow!("avatar asset loader is busy or unavailable"))?;
        Ok(loaded)
    }
}

pub(super) fn poll<T>(receiver: &Load<T>) -> Option<Result<T>> {
    match receiver.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            Some(Err(anyhow::anyhow!("avatar asset loader stopped")))
        }
    }
}

pub(super) fn asset_path(path: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        !path.contains(['\0', '#']) && !path.contains("://"),
        "invalid avatar asset path"
    );
    let path = PathBuf::from(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .context("avatar asset directory unavailable")?
            .join(path))
    }
}
