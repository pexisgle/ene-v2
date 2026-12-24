//! What a Wayland compositor tells of its windows, where it speaks the wlroots
//! toplevel protocol, and of the person, where it speaks the idle one.

use crate::observation::{Observation, Window};
use std::{collections::HashMap, io::ErrorKind, time::Instant};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{ObjectId, WaylandError},
    delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self as idle, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1},
};

/// How long the person does nothing before the compositor says so.
const IDLE_MS: u32 = 1_000;

/// The connection the compositor tells its windows on.
#[derive(Debug)]
pub struct Toplevels {
    queue: EventQueue<Desktop>,
    desktop: Desktop,
    /// Whether the compositor tells when the person is away.
    tells_idle: bool,
}

impl Toplevels {
    pub(super) fn connect() -> Option<Self> {
        let connection = Connection::connect_to_env().ok()?;
        let (globals, mut queue) = registry_queue_init::<Desktop>(&connection).ok()?;
        let handle = queue.handle();
        let _manager: ZwlrForeignToplevelManagerV1 = globals.bind(&handle, 1..=3, ()).ok()?;
        let tells_idle = watch_idle(&globals, &handle).is_some();
        let mut desktop = Desktop::default();
        // The first answer names the windows, the second one describes them.
        queue.roundtrip(&mut desktop).ok()?;
        queue.roundtrip(&mut desktop).ok()?;
        Some(Self {
            queue,
            desktop,
            tells_idle,
        })
    }

    pub(super) fn observe(&mut self) -> Observation {
        if !self.listen() {
            return Observation::default();
        }
        let away = |since: Instant| u64::from(IDLE_MS / 1000) + since.elapsed().as_secs();
        Observation {
            window: self.desktop.in_front(),
            idle_seconds: self
                .tells_idle
                .then(|| self.desktop.idle_since.map_or(0, away)),
        }
    }

    pub(super) fn covered(&mut self) -> bool {
        self.listen() && self.desktop.windows().any(|window| window.fullscreen)
    }

    /// Takes in what the compositor said since the last time, without waiting.
    /// False once it says nothing more.
    fn listen(&mut self) -> bool {
        let heard = nonblocking(self.queue.flush())
            && self.queue.dispatch_pending(&mut self.desktop).is_ok()
            && self
                .queue
                .prepare_read()
                .is_none_or(|guard| nonblocking(guard.read()))
            && self.queue.dispatch_pending(&mut self.desktop).is_ok();
        self.desktop.finished |= !heard;
        !self.desktop.finished
    }
}

fn watch_idle(globals: &GlobalList, queue: &QueueHandle<Desktop>) -> Option<ExtIdleNotificationV1> {
    let seat: WlSeat = globals.bind(queue, 1..=9, ()).ok()?;
    let notifier: ExtIdleNotifierV1 = globals.bind(queue, 1..=2, ()).ok()?;
    Some(if notifier.version() >= 2 {
        // This one does not count a video that keeps the screen on.
        notifier.get_input_idle_notification(IDLE_MS, &seat, queue, ())
    } else {
        notifier.get_idle_notification(IDLE_MS, &seat, queue, ())
    })
}

fn nonblocking<T>(result: Result<T, WaylandError>) -> bool {
    match result {
        Ok(_) => true,
        Err(WaylandError::Io(error)) => error.kind() == ErrorKind::WouldBlock,
        Err(_) => false,
    }
}

/// What the compositor said so far.
#[derive(Debug, Default)]
struct Desktop {
    toplevels: HashMap<ObjectId, Toplevel>,
    idle_since: Option<Instant>,
    /// Whether the compositor stopped telling.
    finished: bool,
}

/// One window: what holds, and what the compositor is still describing.
#[derive(Debug, Default)]
struct Toplevel {
    now: Description,
    next: Description,
}

#[derive(Clone, Debug, Default)]
struct Description {
    title: String,
    app_id: String,
    activated: bool,
    /// Whether it is in front and takes up a whole screen.
    fullscreen: bool,
}

impl Desktop {
    fn windows(&self) -> impl Iterator<Item = &Description> {
        self.toplevels.values().map(|toplevel| &toplevel.now)
    }

    fn in_front(&self) -> Option<Window> {
        let window = self.windows().find(|window| window.activated)?;
        Window::described(window.title.clone(), window.app_id.clone())
    }
}

delegate_noop!(Desktop: ignore WlSeat);
delegate_noop!(Desktop: ignore ExtIdleNotifierV1);

impl Dispatch<WlRegistry, GlobalListContents> for Desktop {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for Desktop {
    fn event(
        desktop: &mut Self,
        _: &ExtIdleNotificationV1,
        event: idle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            idle::Event::Idled => desktop.idle_since = Some(Instant::now()),
            idle::Event::Resumed => desktop.idle_since = None,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Desktop {
    event_created_child!(Desktop, ZwlrForeignToplevelManagerV1, [
        manager::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);

    fn event(
        desktop: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            manager::Event::Toplevel { toplevel } => {
                desktop.toplevels.insert(toplevel.id(), Toplevel::default());
            }
            manager::Event::Finished => desktop.finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Desktop {
    fn event(
        desktop: &mut Self,
        window: &ZwlrForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, handle::Event::Closed) {
            desktop.toplevels.remove(&window.id());
            window.destroy();
            return;
        }
        let Some(Toplevel { now, next }) = desktop.toplevels.get_mut(&window.id()) else {
            return;
        };
        match event {
            handle::Event::Title { title } => next.title = title,
            handle::Event::AppId { app_id } => next.app_id = app_id,
            handle::Event::State { state } => {
                next.activated = holds(&state, handle::State::Activated);
                next.fullscreen = next.activated && holds(&state, handle::State::Fullscreen);
            }
            handle::Event::Done => *now = next.clone(),
            _ => {}
        }
    }
}

/// Whether the states a window is in, sent as an array of 32-bit numbers, hold
/// `state`.
fn holds(states: &[u8], state: handle::State) -> bool {
    let (states, _) = states.as_chunks::<4>();
    states
        .iter()
        .any(|bytes| u32::from_ne_bytes(*bytes) == state as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn states(states: &[handle::State]) -> Vec<u8> {
        let numbers = states.iter().map(|state| *state as u32);
        numbers.flat_map(u32::to_ne_bytes).collect()
    }

    #[test]
    fn a_window_is_in_the_states_it_was_sent_with() {
        let in_front = states(&[handle::State::Maximized, handle::State::Activated]);
        assert!(holds(&in_front, handle::State::Activated));
        assert!(!holds(&in_front, handle::State::Fullscreen));
        assert!(!holds(&[], handle::State::Activated));
        // Truncated bytes are no state.
        assert!(!holds(&in_front[..7], handle::State::Activated));
    }
}
