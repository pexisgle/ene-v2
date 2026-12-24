//! The Windows notification area. Its icon belongs to a thread with a message
//! loop, which is this module's own.

use super::{Menu, RETRY_INTERVAL, icon_rgba};
use crate::windows::messages::pump_until;
use anyhow::Result;
use std::{
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use tray_icon::{
    MouseButton, MouseButtonState, TrayIcon, TrayIconEvent,
    menu::{MenuEvent, MenuItem},
};

/// How long the thread waits between checks of its stop token.
const POLL: Duration = Duration::from_millis(100);
/// How long shutdown waits for the thread before the process exits.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Owns the tray: dropping it removes the icon.
#[derive(Debug)]
pub struct Tray {
    stop: CancellationToken,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Tray {
    fn drop(&mut self) {
        // The thread owns the icon: joining it removes the ghost icon the shell
        // would otherwise keep until the pointer hovers over it. A shell that
        // hangs never lets the thread see its token, so the wait is bounded.
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + JOIN_TIMEOUT;
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _joined = thread.join();
            }
        }
    }
}

pub(super) fn launch<T: Clone + Send + Sync + 'static>(menu: Menu<T>) -> Tray {
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let thread = std::thread::Builder::new()
        .name("ene-tray".into())
        .spawn(move || {
            if let Err(error) = run(&menu, &stopped) {
                tracing::warn!(%error, "system tray stopped");
            }
        });
    Tray {
        stop,
        thread: thread.ok(),
    }
}

/// Installs the icon and the click handlers. A shell that is not ready yet
/// rejects the registration.
fn install<T: Clone + Send + Sync + 'static>(menu: &Menu<T>) -> Result<TrayIcon> {
    let shown = tray_icon::menu::Menu::new();
    for (index, (label, _)) in menu.items.iter().enumerate() {
        shown.append(&MenuItem::with_id(index.to_string(), *label, true, None))?;
    }
    let from_menu = menu.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if let Ok(index) = event.id.0.parse() {
            from_menu.pick(index);
        }
    })));
    let from_icon = menu.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            from_icon.pick(0);
        }
    }));
    let icon = tray_icon::Icon::from_resource(1, None)
        .or_else(|_| tray_icon::Icon::from_rgba(icon_rgba(), 32, 32))?;
    Ok(TrayIcon::builder()
        .with_icon(icon)
        .with_tooltip("ene")
        .with_menu(Box::new(shown))
        .with_menu_on_left_click(false)
        .build()?)
}

/// Keeps the icon in the tray until `stop`, offering it again while the shell
/// does not take it, and pumps its messages.
fn run<T: Clone + Send + Sync + 'static>(menu: &Menu<T>, stop: &CancellationToken) -> Result<()> {
    let mut icon = None;
    let mut offer = Instant::now();
    while !stop.is_cancelled() {
        if icon.is_none() && Instant::now() >= offer {
            offer = Instant::now() + RETRY_INTERVAL;
            icon = install(menu)
                .inspect_err(|error| tracing::debug!(%error, "the tray took no icon yet"))
                .ok();
        }
        pump_until(Instant::now() + POLL)?;
    }
    Ok(())
}
