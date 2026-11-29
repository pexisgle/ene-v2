//! Opening the frameless transparent `CompanionPod` window and its tray wiring.

use crate::{Local, network, renderer::Renderer, tray, ui, window};
use gpui::{
    AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowDecorations,
    WindowKind, WindowOptions, point, px, size,
};
use std::path::PathBuf;
use tokio::sync::mpsc;

/// The pod's opening size; the window then resizes itself as the bubble grows.
const POD_SIZE: (f32, f32) = (444., 232.);
/// The smallest frame the pod will accept, set on the window itself.
const POD_MIN: (f32, f32) = (360., 188.);
/// The title the pod window is created with, matched by `PodWindow::current`.
#[cfg(windows)]
const POD_TITLE: &str = ene_platform_os::window::POD_TITLE;
#[cfg(not(windows))]
const POD_TITLE: &str = "ene-companion-pod";

/// Bottom-right pod placement on the primary display.
fn pod_bounds(cx: &gpui::App, pod: (f32, f32)) -> Bounds<gpui::Pixels> {
    let pod = size(px(pod.0), px(pod.1));
    if let Some(display) = cx.primary_display() {
        let screen = display.bounds();
        let x = (screen.right() - pod.width - px(28.)).max(screen.left() + px(16.));
        let y = (screen.bottom() - pod.height - px(64.)).max(screen.top() + px(16.));
        Bounds::new(point(x, y), pod)
    } else {
        Bounds::centered(None, pod, cx)
    }
}

/// Drops the DWM frame so the transparent pod has no system chrome.
fn attach_pod_window() {
    #[cfg(windows)]
    if let Some(pod) = ene_platform_os::window::PodWindow::current() {
        pod.suppress_dwm_frame();
        pod.keep_topmost();
    }
}

/// The window and tray wiring handed to the gpui event loop.
pub(crate) struct DesktopInit {
    pub(crate) actions: mpsc::Sender<network::Action>,
    pub(crate) updates: mpsc::Receiver<network::Update>,
    pub(crate) renderer: Option<Renderer>,
    pub(crate) config: PathBuf,
    pub(crate) local: Local,
    pub(crate) managed_host: bool,
    pub(crate) events: mpsc::UnboundedSender<crate::sound::VoiceEvent>,
    pub(crate) frame: std::sync::Arc<ene_client_core::frame::AvatarFrameState>,
    pub(crate) resident: tray::Resident,
    pub(crate) tray_actions: mpsc::Receiver<tray::Action>,
    pub(crate) open_settings: bool,
}

pub(crate) fn open(init: DesktopInit) {
    let DesktopInit {
        actions,
        updates,
        renderer,
        config,
        local,
        managed_host,
        events,
        frame,
        resident,
        mut tray_actions,
        open_settings,
    } = init;
    gpui::application()
        .with_assets(ui::icons::EmbeddedAssets)
        .run(move |cx| {
            ui::theme::init_components(cx);
            window::bind_keys(cx);
            let bounds = pod_bounds(cx, POD_SIZE);
            let result = gpui::open_window(
                WindowOptions {
                    #[cfg(windows)]
                    kind: WindowKind::PopUp,
                    #[cfg(not(windows))]
                    kind: WindowKind::Floating,
                    window_background: WindowBackgroundAppearance::Transparent,
                    window_decorations: Some(WindowDecorations::Client),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(POD_MIN.0), px(POD_MIN.1))),
                    app_id: Some("ene-client".into()),
                    is_movable: true,
                    is_resizable: false,
                    titlebar: None,
                    focus: true,
                    ..Default::default()
                },
                cx,
                move |win, cx| {
                    win.set_window_title(POD_TITLE);
                    win.on_window_should_close(cx, move |win, _| {
                        if resident.load(std::sync::atomic::Ordering::Acquire) {
                            win.minimize_window();
                            return false;
                        }
                        true
                    });
                    cx.new(|cx| {
                        window::Window::new(
                            win,
                            cx,
                            window::WindowInit {
                                actions,
                                updates,
                                renderer,
                                config,
                                local,
                                managed_host,
                                events,
                                frame,
                            },
                        )
                    })
                },
            );
            let Ok((handle, content)) = result else {
                tracing::error!("desktop window could not be opened");
                cx.quit();
                return;
            };
            attach_pod_window();
            if open_settings {
                content.update(cx, window::Window::open_settings);
            }
            cx.spawn(async move |cx| {
                while let Some(action) = tray_actions.recv().await {
                    let result = cx.update(|cx| {
                        handle.update(cx, |_, window, cx| {
                            content
                                .update(cx, |content, cx| content.tray_action(&action, window, cx));
                        })
                    });
                    if result.is_err() {
                        break;
                    }
                }
            })
            .detach();
            cx.activate(true);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}
