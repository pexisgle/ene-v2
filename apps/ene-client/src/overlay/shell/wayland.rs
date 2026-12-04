//! A layer-shell window state where the compositor supports one.

use super::wayland_events::{self, WaylandEvents};
use anyhow::Result;
use exwlshellev::{
    WindowState,
    reexport::{Anchor, KeyboardInteractivity, Layer},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};

struct Registry;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[derive(Debug)]
pub struct LayerShell {
    pub state: WindowState<()>,
    pub events: Option<WaylandEvents>,
}

/// Whether the session's Wayland compositor offers the layer shell that both
/// the avatar overlay and the pod need. False without a Wayland session.
pub(crate) fn layer_shell_available() -> bool {
    Connection::connect_to_env()
        .ok()
        .and_then(|connection| registry_queue_init::<Registry>(&connection).ok())
        .is_some_and(|(globals, _)| has_layer_shell(&globals))
}

fn has_layer_shell(globals: &wayland_client::globals::GlobalList) -> bool {
    globals.contents().with_list(|items| {
        items
            .iter()
            .any(|global| global.interface == "zwlr_layer_shell_v1" && global.version >= 3)
    })
}

/// Returns a layer shell where the compositor supports it. A regular
/// toplevel is used when the Wayland connection has no layer-shell global.
pub(crate) fn open() -> Result<Option<LayerShell>> {
    let connection = Connection::connect_to_env()?;
    // The data device and the fullscreen watcher read the same registry, so
    // one roundtrip covers the whole overlay connection.
    let (globals, _) = registry_queue_init::<Registry>(&connection)?;
    if !has_layer_shell(&globals) {
        return Ok(None);
    }
    let events = Some(wayland_events::WaylandEvents::open(&connection, &globals));
    let state = WindowState::new("ene-client-avatar")
        .with_connection(Some(connection.into()))
        .with_allscreens()
        .with_use_display_handle(true)
        .with_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right)
        .with_layer(Layer::Top)
        .with_exclusive_zone(-1)
        .with_keyboard_interacivity(KeyboardInteractivity::None)
        .with_events_transparent(true)
        .build()?;
    Ok(Some(LayerShell { state, events }))
}
