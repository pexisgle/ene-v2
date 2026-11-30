use crate::asset::{Clip, Model};
use anyhow::{Context, Result};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::Arc,
    thread,
};

pub(super) type Load<T> = flume::Receiver<Result<T>>;
type Job = Box<dyn FnOnce() + Send>;

pub(crate) struct Loader(flume::Sender<Job>);

impl Loader {
    pub fn new() -> std::io::Result<Self> {
        let (jobs, queue) = flume::bounded::<Job>(64);
        for _ in 0..2 {
            let queue = queue.clone();
            thread::Builder::new()
                .name("avatar-assets".into())
                .spawn(move || {
                    while let Ok(job) = queue.recv() {
                        job();
                    }
                })?;
        }
        Ok(Self(jobs))
    }

    pub(super) fn model(&self, path: PathBuf) -> Result<Load<Model>> {
        self.start(move || Model::load(&path))
    }

    pub(super) fn motion(&self, path: PathBuf) -> Result<Load<Arc<Clip>>> {
        self.start(move || Clip::load(&path).map(Arc::new))
    }

    fn start<T: Send + 'static>(
        &self,
        load: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Load<T>> {
        let (result, loaded) = flume::bounded(1);
        self.0
            .try_send(Box::new(move || {
                if !result.is_disconnected() {
                    let loaded = catch_unwind(AssertUnwindSafe(load)).unwrap_or_else(|_| {
                        Err(anyhow::anyhow!("avatar asset could not be decoded"))
                    });
                    let _closed = result.send(loaded);
                }
            }))
            .map_err(|_| anyhow::anyhow!("avatar asset loader is busy or unavailable"))?;
        Ok(loaded)
    }
}

pub(super) fn poll<T>(receiver: &Load<T>) -> Option<Result<T>> {
    match receiver.try_recv() {
        Ok(result) => Some(result),
        Err(flume::TryRecvError::Empty) => None,
        Err(flume::TryRecvError::Disconnected) => {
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
