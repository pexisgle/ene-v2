//! Durable renderer placement, scoped to the Desktop client that owns it.

use crate::overlay::core::avatar::CharacterConfig;
use ene_vrm_wgpu::character::valid_position;
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
};
use tracing::warn;

const MAX_LAYOUT_BYTES: u64 = 1024 * 1024;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Location {
    monitor: Option<String>,
    position: Option<[f32; 2]>,
}

impl From<&CharacterConfig> for Location {
    fn from(config: &CharacterConfig) -> Self {
        Self {
            monitor: config.monitor.clone(),
            position: config.position,
        }
    }
}

/// One companion's place on this desktop. Older files also hold a `binding`
/// the host once set, which is ignored.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    local: Location,
}

type Layouts = BTreeMap<String, Saved>;

pub(crate) struct Layout {
    layouts: Layouts,
    pending: Arc<Pending>,
    writer: Option<JoinHandle<()>>,
}

/// The newest layout waiting for the writer, or the request to stop writing.
#[derive(Default)]
struct Pending {
    state: Mutex<Waiting>,
    ready: Condvar,
}

#[derive(Default)]
struct Waiting {
    latest: Option<Layouts>,
    closed: bool,
}

impl Pending {
    fn send(&self, layouts: Layouts) {
        self.state.lock().latest = Some(layouts);
        self.ready.notify_one();
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.ready.notify_one();
    }

    fn take(&self) -> Option<Layouts> {
        let mut state = self.state.lock();
        loop {
            if let Some(layouts) = state.latest.take() {
                return Some(layouts);
            }
            if state.closed {
                return None;
            }
            self.ready.wait(&mut state);
        }
    }
}

impl Layout {
    pub(crate) fn open(path: PathBuf) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        let layouts = read(&path).unwrap_or_else(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(%error, "could not read avatar placement");
            }
            Layouts::new()
        });
        let pending = Arc::new(Pending::default());
        let saves = pending.clone();
        let writer = thread::Builder::new()
            .name("avatar-layout".into())
            .spawn(move || {
                while let Some(layouts) = saves.take() {
                    if let Err(error) = write(&path, &layouts) {
                        warn!(%error, "could not save avatar placement");
                    }
                }
            })
            .map_err(|error| warn!(%error, "could not start avatar placement writer"))
            .ok()?;
        Some(Self {
            layouts,
            pending,
            writer: Some(writer),
        })
    }

    /// Puts a companion back where it last stood on this desktop.
    pub(crate) fn restore(&self, character: &str, config: &mut CharacterConfig) {
        if let Some(saved) = self.layouts.get(character) {
            config.monitor.clone_from(&saved.local.monitor);
            config.position = saved.local.position;
        }
    }

    pub(crate) fn moved(&mut self, character: &str, config: &CharacterConfig) {
        let local = Location::from(config);
        if self
            .layouts
            .get(character)
            .is_none_or(|saved| saved.local != local)
        {
            self.layouts.insert(character.to_owned(), Saved { local });
            self.queue_save();
        }
    }

    fn queue_save(&self) {
        // Only the newest full layout needs to be written after an in-flight save.
        self.pending.send(self.layouts.clone());
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        self.pending.close();
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            warn!("the avatar placement writer panicked");
        }
    }
}

fn read(path: &Path) -> io::Result<Layouts> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_LAYOUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LAYOUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "avatar placement is too large",
        ));
    }
    let mut layouts: Layouts = serde_json::from_slice(&bytes)?;
    layouts.retain(|_, saved| valid_position(saved.local.position));
    Ok(layouts)
}

fn write(path: &Path, layouts: &Layouts) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "avatar placement needs a directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(temp.as_file_mut(), layouts)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
