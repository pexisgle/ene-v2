//! Durable renderer placement, scoped to the Desktop client that owns it.

use crate::overlay::core::avatar::{CharacterConfig as Config, PlacementChanges};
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

impl From<&Config> for Location {
    fn from(config: &Config) -> Self {
        Self {
            monitor: config.monitor.clone(),
            position: config.position,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    binding: Location,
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

    pub(crate) fn restore(&mut self, character: &str, config: &mut Config) {
        let binding = Location::from(&*config);
        if let Some(saved) = self.layouts.get(character)
            && saved.binding == binding
        {
            config.monitor.clone_from(&saved.local.monitor);
            config.position = saved.local.position;
            return;
        }
        let replaced = self.layouts.insert(
            character.to_owned(),
            Saved {
                local: binding.clone(),
                binding,
            },
        );
        if replaced.is_some() {
            self.queue_save();
        }
    }

    /// An explicit binding change supersedes the saved local placement it changed.
    pub(crate) fn rebind(&mut self, character: &str, update: PlacementChanges, applied: &Config) {
        if let Some(saved) = self.layouts.get_mut(character) {
            let next = Saved {
                binding: Location {
                    monitor: if update.monitor {
                        applied.monitor.clone()
                    } else {
                        saved.binding.monitor.clone()
                    },
                    position: if update.position {
                        applied.position
                    } else {
                        saved.binding.position
                    },
                },
                local: Location::from(applied),
            };
            if *saved != next {
                *saved = next;
                self.queue_save();
            }
        }
    }

    pub(crate) fn moved(&mut self, character: &str, config: &Config) {
        if let Some(saved) = self.layouts.get_mut(character) {
            let location = Location::from(config);
            if saved.local != location {
                saved.local = location;
                self.queue_save();
            }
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
    layouts.retain(|_, saved| {
        saved.local.position.is_none_or(|position| {
            position
                .iter()
                .all(|value| value.is_finite() && value.abs() <= 1_000_000.)
        })
    });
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
