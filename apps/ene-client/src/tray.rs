use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
#[derive(Clone)]
pub(crate) enum Action {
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

#[cfg(any(windows, target_os = "linux"))]
const MENU: [(&str, Action); 7] = [
    ("会話を開く", Action::Chat),
    ("設定を開く", Action::Settings),
    ("ウィンドウを隠す", Action::Hide),
    ("自動マイクのオン・オフ", Action::ToggleAutoMic),
    ("音声のオン・オフ", Action::Mute),
    ("アバターを中央に戻す", Action::Center),
    ("ene を終了", Action::Quit),
];

/// How often a failed Windows tray registration is retried.
#[cfg(windows)]
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// About a minute of retries covers a shell that Explorer restarts.
#[cfg(windows)]
const MAX_ATTEMPTS: u8 = 31;
/// How long shutdown waits for the tray thread before the process exits.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) type Resident = Arc<AtomicBool>;
type Sender = mpsc::Sender<Action>;

pub(crate) struct TrayHandle {
    resident: Resident,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TrayHandle {
    /// Whether the shell accepted the icon, which keeps the window resident.
    pub(crate) fn resident(&self) -> Resident {
        self.resident.clone()
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        // The tray thread owns the icon: joining it removes the ghost icon the
        // shell would otherwise keep until the pointer hovers over it. A
        // panicking window never sends the exit event, so the wait is bounded.
        if let Some(thread) = self.thread.take() {
            let deadline = std::time::Instant::now() + JOIN_TIMEOUT;
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _joined = thread.join();
            }
        }
        self.resident.store(false, Ordering::Release);
    }
}

pub(crate) fn start(
    runtime: &tokio::runtime::Runtime,
    stop: tokio_util::sync::CancellationToken,
    send: Sender,
) -> TrayHandle {
    let resident = Arc::new(AtomicBool::new(false));
    let thread = launch(runtime, resident.clone(), send, stop);
    TrayHandle { resident, thread }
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
    runtime: &tokio::runtime::Runtime,
    resident: Resident,
    send: Sender,
    stop: tokio_util::sync::CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    use ksni::TrayMethods as _;
    runtime.spawn(async move {
        while !stop.is_cancelled() {
            let tray = Linux {
                resident: resident.clone(),
                send: send.clone(),
            };
            if let Ok(handle) = tray.spawn().await {
                resident.store(true, Ordering::Release);
                stop.cancelled().await;
                handle.shutdown().await;
                resident.store(false, Ordering::Release);
                return;
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
            }
        }
    });
    None
}

#[cfg(target_os = "linux")]
struct Linux {
    resident: Resident,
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

    fn watcher_online(&self) {
        self.resident.store(true, Ordering::Release);
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.resident.store(false, Ordering::Release);
        true
    }
}

#[cfg(windows)]
mod windows_tray {
    use super::{Action, MAX_ATTEMPTS, MENU, RETRY_INTERVAL, Resident, Sender, icon_rgba};
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIcon, TrayIconEvent,
        menu::{self, Menu, MenuItem},
    };
    use winit::{
        application::ApplicationHandler,
        event::{StartCause, WindowEvent},
        event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
        platform::windows::EventLoopBuilderExtWindows as _,
        window::WindowId,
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

    struct Worker {
        resident: Resident,
        send: Sender,
        icon: Option<TrayIcon>,
        attempts: u8,
    }

    impl Worker {
        fn install(&mut self, event_loop: &ActiveEventLoop) {
            self.attempts = self.attempts.saturating_add(1);
            match install(&self.send) {
                Ok(icon) => {
                    self.icon = Some(icon);
                    self.resident.store(true, Ordering::Release);
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
                Err(error) if self.attempts < MAX_ATTEMPTS => {
                    tracing::debug!(
                        %error,
                        attempt = self.attempts,
                        "system tray registration will retry"
                    );
                    event_loop
                        .set_control_flow(ControlFlow::WaitUntil(Instant::now() + RETRY_INTERVAL));
                }
                Err(error) => {
                    tracing::warn!(%error, "system tray registration failed");
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
        }
    }

    impl ApplicationHandler<()> for Worker {
        fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
            if matches!(
                cause,
                StartCause::Init | StartCause::ResumeTimeReached { .. }
            ) && self.icon.is_none()
            {
                self.install(event_loop);
            }
        }

        fn resumed(&mut self, _: &ActiveEventLoop) {}

        fn user_event(&mut self, event_loop: &ActiveEventLoop, (): ()) {
            self.icon = None;
            self.resident.store(false, Ordering::Release);
            event_loop.exit();
        }

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    pub(super) fn run(
        handle: &tokio::runtime::Handle,
        resident: &Resident,
        send: Sender,
        stop: tokio_util::sync::CancellationToken,
    ) {
        let Ok(events) = EventLoop::<()>::with_user_event()
            .with_any_thread(true)
            .with_dpi_aware(false)
            .build()
        else {
            tracing::warn!("system tray event loop unavailable");
            return;
        };
        let proxy = events.create_proxy();
        handle.spawn(async move {
            stop.cancelled().await;
            let _closed = proxy.send_event(());
        });
        let _closed = events.run_app(&mut Worker {
            resident: resident.clone(),
            send,
            icon: None,
            attempts: 0,
        });
        resident.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
fn launch(
    runtime: &tokio::runtime::Runtime,
    resident: Resident,
    send: Sender,
    stop: tokio_util::sync::CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("ene-tray".into())
        .spawn(move || windows_tray::run(&handle, &resident, send, stop))
        .ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn launch(
    _: &tokio::runtime::Runtime,
    _: Resident,
    _: Sender,
    _: tokio_util::sync::CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    None
}
