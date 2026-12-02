//! Receives Wayland file drops and the compositor's fullscreen state.

use super::visibility;
use std::{
    io::Read as _,
    os::fd::AsFd as _,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents},
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};

const MIME: &str = "text/uri-list";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub struct FileDrop {
    pub surface: WlSurface,
    pub position: [f64; 2],
    pub paths: Vec<PathBuf>,
}

pub struct WaylandEvents {
    queue: EventQueue<State>,
    state: State,
    _seat: Option<WlSeat>,
    _device: Option<WlDataDevice>,
    _visibility: Option<visibility::Manager>,
}

impl std::fmt::Debug for WaylandEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandEvents").finish_non_exhaustive()
    }
}

impl WaylandEvents {
    /// Binds the data device and the toplevel watcher from the registry the
    /// caller already read, so connecting never costs a second roundtrip.
    pub(crate) fn open(connection: &Connection, globals: &GlobalList) -> anyhow::Result<Self> {
        let queue = connection.new_event_queue::<State>();
        let handle = queue.handle();
        // A compositor without an input seat still presents the overlay; only
        // file drops need the seat, and the fullscreen watcher is independent.
        let seat = globals.bind::<WlSeat, _, _>(&handle, 1..=7, ()).ok();
        let device = seat.as_ref().and_then(|seat| {
            globals
                .bind::<WlDataDeviceManager, _, _>(&handle, 1..=3, ())
                .ok()
                .map(|manager| manager.get_data_device(seat, &handle, ()))
        });
        let visibility = visibility::listen(globals, &handle);
        Ok(Self {
            queue,
            state: State::default(),
            _seat: seat,
            _device: device,
            _visibility: visibility,
        })
    }

    pub fn fullscreen(&self) -> bool {
        self.state.visibility.fullscreen()
    }

    /// The layer shell dispatches the common Wayland connection. This drains
    /// the events buffered for the data device without reading from the socket.
    pub fn poll(&mut self) -> anyhow::Result<Option<FileDrop>> {
        self.queue.dispatch_pending(&mut self.state)?;
        // `accept` and `receive` only reach the source application once the
        // queue is flushed, and the transfer cannot start before that.
        self.queue.flush()?;
        let Some(transfer) = self.state.transfer.take() else {
            return Ok(None);
        };
        if !transfer.reader.is_finished() {
            self.state.transfer = Some(transfer);
            return Ok(None);
        }
        let paths = transfer.reader.join().unwrap_or_default();
        if transfer.target.offer.version() >= 3 {
            transfer.target.offer.finish();
        }
        transfer.target.offer.destroy();
        Ok(Some(FileDrop {
            surface: transfer.target.surface,
            position: transfer.target.position,
            paths,
        }))
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) visibility: visibility::Visibility,
    current: Option<Target>,
    transfer: Option<Transfer>,
}

struct Transfer {
    target: Target,
    reader: JoinHandle<Vec<PathBuf>>,
}

struct Target {
    offer: WlDataOffer,
    surface: WlSurface,
    position: [f64; 2],
    supported: bool,
}

impl State {
    fn clear(&mut self) {
        if let Some(target) = self.current.take() {
            target.offer.destroy();
        }
    }

    fn start_drop(&mut self) {
        let Some(target) = self.current.take() else {
            return;
        };
        if !target.supported || self.transfer.is_some() {
            target.offer.destroy();
            return;
        }
        if let Ok((read, write)) = UnixStream::pair()
            && read.set_read_timeout(Some(Duration::from_secs(2))).is_ok()
            && let Ok(reader) = thread::Builder::new()
                .name("ene-wayland-file-drop".into())
                .spawn(move || {
                    let mut bytes = String::new();
                    if read.take(MAX_BYTES + 1).read_to_string(&mut bytes).is_err()
                        || bytes.len() as u64 > MAX_BYTES
                    {
                        return Vec::new();
                    }
                    file_paths(&bytes)
                })
        {
            target.offer.receive(MIME.into(), write.as_fd());
            self.transfer = Some(Transfer { target, reader });
        } else {
            target.offer.destroy();
        }
    }
}

fn file_paths(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|line| {
            let uri = url::Url::parse(line.trim()).ok()?;
            if uri.scheme() != "file" {
                return None;
            }
            uri.to_file_path().ok()
        })
        .take(8)
        .collect()
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlDataDeviceManager);

impl Dispatch<WlDataOffer, AtomicBool> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        supported: &AtomicBool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && mime_type == MIME
        {
            supported.store(true, Ordering::Relaxed);
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    event_created_child!(State, WlDataDevice, [wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, AtomicBool::new(false))]);

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                state.clear();
                if let Some(offer) = id {
                    let supported = offer
                        .data::<AtomicBool>()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed));
                    offer.accept(serial, supported.then(|| MIME.into()));
                    if supported && offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                    }
                    state.current = Some(Target {
                        offer,
                        surface,
                        position: [x, y],
                        supported,
                    });
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(target) = &mut state.current {
                    target.position = [x, y];
                }
            }
            wl_data_device::Event::Drop => state.start_drop(),
            wl_data_device::Event::Leave => state.clear(),
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_file_uris_are_decoded_and_other_schemes_ignored() {
        let files = file_paths(
            "# list\r\nfile:///tmp/a%20b.txt\r\nhttps://localhost/a\r\nfile://host/remote.txt\r\n",
        );
        assert_eq!(files, [PathBuf::from("/tmp/a b.txt")]);
    }
}
