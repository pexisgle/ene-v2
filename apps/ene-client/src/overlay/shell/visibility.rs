//! Fullscreen state advertised by wlroots. Window titles and app IDs are ignored.

use super::wayland_events::State;
use std::collections::HashMap;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, backend::ObjectId, event_created_child,
    globals::GlobalList,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1 as handle, zwlr_foreign_toplevel_manager_v1 as manager,
};

pub(crate) type Manager = manager::ZwlrForeignToplevelManagerV1;
type Handle = handle::ZwlrForeignToplevelHandleV1;

pub(super) fn listen(globals: &GlobalList, queue: &QueueHandle<State>) -> Option<Manager> {
    globals.bind(queue, 1..=3, ()).ok()
}

#[derive(Default)]
pub(crate) struct Visibility {
    windows: HashMap<ObjectId, Window>,
}

struct Window {
    handle: Handle,
    pending_fullscreen: bool,
    fullscreen: bool,
}

impl Window {
    fn new(handle: &Handle) -> Self {
        Self {
            handle: handle.clone(),
            pending_fullscreen: false,
            fullscreen: false,
        }
    }
}

impl Visibility {
    pub(crate) fn fullscreen(&self) -> bool {
        self.windows.values().any(|window| window.fullscreen)
    }

    /// Releases every toplevel handle the manager advertised.
    fn destroy(&mut self) {
        for (_, window) in self.windows.drain() {
            window.handle.destroy();
        }
    }
}

impl Dispatch<Manager, ()> for State {
    event_created_child!(State, Manager, [manager::EVT_TOPLEVEL_OPCODE => (Handle, ())]);

    fn event(
        state: &mut Self,
        _: &Manager,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let manager::Event::Finished = event {
            state.visibility.destroy();
        }
    }
}

impl Dispatch<Handle, ()> for State {
    fn event(
        state: &mut Self,
        window: &Handle,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            handle::Event::State { state: bytes } => {
                let window = state
                    .visibility
                    .windows
                    .entry(window.id())
                    .or_insert_with(|| Window::new(window));
                window.pending_fullscreen = active_fullscreen(&bytes);
            }
            handle::Event::Done => {
                let window = state
                    .visibility
                    .windows
                    .entry(window.id())
                    .or_insert_with(|| Window::new(window));
                window.fullscreen = window.pending_fullscreen;
            }
            handle::Event::Closed => {
                if let Some(window) = state.visibility.windows.remove(&window.id()) {
                    window.handle.destroy();
                }
            }
            _ => {}
        }
    }
}

fn active_fullscreen(bytes: &[u8]) -> bool {
    let (entries, _) = bytes.as_chunks::<4>();
    let has = |state: handle::State| {
        entries
            .iter()
            .any(|entry| u32::from_ne_bytes(*entry) == state as u32)
    };
    has(handle::State::Activated) && has(handle::State::Fullscreen)
}
