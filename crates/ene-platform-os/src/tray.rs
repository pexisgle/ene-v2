//! The system tray icon and the actions its menu dispatches.

use tokio::sync::mpsc;

/// An action the desktop was asked to perform, from the tray or the avatar menu.
#[derive(Clone, Debug)]
pub enum Action {
    Chat,
    Select(String),
    AvatarMenu {
        character: String,
        monitor: String,
        position: [i32; 2],
    },
    AvatarHead {
        character: String,
        position: [i32; 2],
    },
    AvatarUnavailable(String),
    OverlayUnavailable,
    AvatarFiles {
        character: String,
        paths: Vec<std::path::PathBuf>,
    },
    Settings,
    Hide,
    ToggleAutoMic,
    Mute,
    Center,
    Quit,
}

/// Where the tray delivers the action a user picked.
pub type Sender = mpsc::Sender<Action>;

#[cfg(any(windows, target_os = "linux"))]
const MENU: [(&str, Action); 7] = [
    ("会話を開く", Action::Chat),
    ("設定を開く", Action::Settings),
    ("ウィンドウを隠す", Action::Hide),
    ("自動マイクのオン・オフ", Action::ToggleAutoMic),
    ("音声のオン・オフ", Action::Mute),
    ("アバターの位置を戻す", Action::Center),
    ("ene を終了", Action::Quit),
];

/// How often a failed Windows tray registration is retried.
#[cfg(windows)]
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// How long the Windows tray thread waits between checks of its stop flag.
#[cfg(windows)]
const POLL: std::time::Duration = std::time::Duration::from_millis(100);
/// About a minute of retries covers a shell that Explorer restarts.
#[cfg(windows)]
const MAX_ATTEMPTS: u8 = 31;
/// How often a tray service that is not on the bus yet is looked for.
#[cfg(target_os = "linux")]
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// How long shutdown waits for the tray thread before the process exits.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The signal the tray thread watches for shutdown.
///
/// It is owned by [`TrayHandle`], so dropping the handle stops the tray without
/// the caller having to thread a token through.
#[derive(Clone, Debug)]
struct Stop(tokio::sync::watch::Sender<bool>);

impl Stop {
    fn new() -> Self {
        let (sender, _receiver) = tokio::sync::watch::channel(false);
        Self(sender)
    }

    fn cancel(&self) {
        self.0.send_replace(true);
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the tray has been asked to shut down.
    #[cfg(target_os = "linux")]
    async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        while !*receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Owns the tray: dropping it removes the icon and joins its thread.
#[derive(Debug)]
pub struct TrayHandle {
    stop: Stop,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        // The tray thread owns the icon: joining it removes the ghost icon the
        // shell would otherwise keep until the pointer hovers over it. A
        // panicking window never observes the stop flag, so the wait is bounded.
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            let deadline = std::time::Instant::now() + JOIN_TIMEOUT;
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _joined = thread.join();
            }
        }
    }
}

/// Starts the tray on its own thread, using `runtime` to host the tray service.
pub fn start(runtime: &tokio::runtime::Handle, send: Sender) -> TrayHandle {
    let stop = Stop::new();
    TrayHandle {
        thread: launch(runtime, stop.clone(), send),
        stop,
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn icon_rgba() -> Vec<u8> {
    (0_i32..32)
        .flat_map(|y| {
            (0_i32..32).flat_map(move |x| {
                let r = (2 * x - 31).pow(2) + (2 * y - 31).pow(2);
                match r {
                    0..=120 => [255, 253, 253, 255],
                    121..=790 => [207, 46, 104, 255],
                    _ => [0, 0, 0, 0],
                }
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn launch(
    runtime: &tokio::runtime::Handle,
    stop: Stop,
    send: Sender,
) -> Option<std::thread::JoinHandle<()>> {
    use ksni::TrayMethods as _;
    runtime.spawn(async move {
        while !stop.is_cancelled() {
            let tray = Linux { send: send.clone() };
            let Ok(handle) = tray.spawn().await else {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(RETRY_INTERVAL) => {}
                }
                continue;
            };
            stop.cancelled().await;
            handle.shutdown().await;
            return;
        }
    });
    None
}

#[cfg(target_os = "linux")]
struct Linux {
    send: Sender,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for Linux {
    fn id(&self) -> String {
        "ene".into()
    }

    fn title(&self) -> String {
        "ene".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mut argb = icon_rgba();
        for pixel in argb.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: argb,
        }]
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _busy = self.send.try_send(Action::Chat);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        MENU.into_iter()
            .map(|(label, action)| {
                ksni::menu::StandardItem {
                    label: label.into(),
                    activate: Box::new(move |tray: &mut Self| {
                        let _busy = tray.send.try_send(action.clone());
                    }),
                    ..Default::default()
                }
                .into()
            })
            .collect()
    }
}

#[cfg(windows)]
mod windows_tray {
    use super::{Action, MAX_ATTEMPTS, MENU, POLL, RETRY_INTERVAL, Sender, Stop, icon_rgba};
    use crate::windows::MessagePump;
    use std::{sync::Arc, time::Instant};
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIcon, TrayIconEvent,
        menu::{self, Menu, MenuItem},
    };

    /// Installs the icon and the click handlers. A shell that is not ready yet
    /// rejects the registration, which is what the retry loop is for.
    fn install(send: &Sender) -> anyhow::Result<TrayIcon> {
        let menu = Menu::new();
        for (index, (label, _)) in MENU.iter().enumerate() {
            menu.append(&MenuItem::with_id(index.to_string(), *label, true, None))?;
        }
        let menu_send = send.clone();
        menu::MenuEvent::set_event_handler(Some(Arc::new(move |event: menu::MenuEvent| {
            if let Some((_, action)) = event
                .id
                .0
                .parse::<usize>()
                .ok()
                .and_then(|index| MENU.get(index))
            {
                let _busy = menu_send.try_send(action.clone());
            }
        })));
        let click_send = send.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _busy = click_send.try_send(Action::Chat);
            }
        }));
        let icon = tray_icon::Icon::from_resource(1, None)
            .or_else(|_| tray_icon::Icon::from_rgba(icon_rgba(), 32, 32))?;
        Ok(TrayIcon::builder()
            .with_icon(icon)
            .with_tooltip("ene")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?)
    }

    fn run_tray(pump: &MessagePump, send: &Sender, stop: &Stop) -> anyhow::Result<()> {
        for attempt in 1..=MAX_ATTEMPTS {
            if stop.is_cancelled() {
                break;
            }
            match install(send) {
                Ok(icon) => {
                    tracing::debug!(shell_icon = icon.rect().is_some(), "system tray registered");
                    while !stop.is_cancelled() {
                        pump.run_until(Some(Instant::now() + POLL))?;
                    }
                    drop(icon);
                    break;
                }
                Err(error) if attempt < MAX_ATTEMPTS => {
                    tracing::debug!(%error, attempt, "system tray registration will retry");
                    if !pump.run_until(Some(Instant::now() + RETRY_INTERVAL))? {
                        break;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn run(send: &Sender, stop: &Stop) {
        let pump = match MessagePump::new() {
            Ok(pump) => pump,
            Err(error) => {
                tracing::warn!(%error, "system tray message pump unavailable");
                return;
            }
        };
        if let Err(error) = run_tray(&pump, send, stop) {
            tracing::warn!(%error, "system tray stopped");
        }
    }
}

#[cfg(windows)]
fn launch(
    _runtime: &tokio::runtime::Handle,
    stop: Stop,
    send: Sender,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("ene-tray".into())
        .spawn(move || windows_tray::run(&send, &stop))
        .ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn launch(
    _runtime: &tokio::runtime::Handle,
    _stop: Stop,
    _send: Sender,
) -> Option<std::thread::JoinHandle<()>> {
    None
}
