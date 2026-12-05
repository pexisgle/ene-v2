//! Opening the frameless transparent `CompanionPod` window and its tray wiring.

use crate::window::layout::{DOCK_HEIGHT, MINI_MIN_HEIGHT, POD_WIDTH};
use crate::{ui, window};
use ene_platform_os::tray;
use gpui::{
    AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowDecorations,
    WindowKind, WindowOptions, point, px, size,
};
use tokio::sync::mpsc;

/// The smallest frame the pod will accept, set on the window itself: the bare
/// dock when the speech rides on the avatar in its own bubble.
const POD_MIN: (f32, f32) = (360., DOCK_HEIGHT);

/// Bottom-right placement on the primary display for the pod's opening size;
/// the window then resizes itself as the bubble grows.
fn pod_bounds(cx: &gpui::App) -> Bounds<gpui::Pixels> {
    let pod = size(px(POD_WIDTH), px(MINI_MIN_HEIGHT));
    if let Some(display) = cx.primary_display() {
        let screen = display.bounds();
        let x = (screen.right() - pod.width - px(28.)).max(screen.left() + px(16.));
        let y = (screen.bottom() - pod.height - px(64.)).max(screen.top() + px(16.));
        Bounds::new(point(x, y), pod)
    } else {
        Bounds::centered(None, pod, cx)
    }
}

/// The window and tray wiring handed to the gpui event loop.
pub(crate) struct DesktopInit {
    pub(crate) window: window::WindowInit,
    pub(crate) tray_actions: mpsc::Receiver<tray::Action>,
    pub(crate) open_settings: bool,
}

pub(crate) fn open(init: DesktopInit) {
    let DesktopInit {
        window: init,
        mut tray_actions,
        open_settings,
    } = init;
    gpui::application()
        .with_assets(ui::icons::EmbeddedAssets)
        .run(move |cx| {
            ui::theme::init_components(cx);
            window::bind_keys(cx);
            let bounds = pod_bounds(cx);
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
                    win.set_window_title("ene-companion-pod");
                    #[cfg(windows)]
                    if let Some(pod) = ene_platform_os::window::PodWindow::for_window(win) {
                        pod.suppress_dwm_frame();
                        pod.keep_topmost();
                    }
                    win.on_window_should_close(cx, |_, cx| {
                        cx.quit();
                        false
                    });
                    cx.new(|cx| window::Window::new(win, cx, init))
                },
            );
            let Ok((handle, content)) = result else {
                tracing::error!("desktop window could not be opened");
                cx.quit();
                return;
            };
            window::Window::open_speech_bubble(&content, cx);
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
