//! Opening the frameless transparent `CompanionPod` window and its tray wiring.

use crate::window::layout::{MINI_MIN_HEIGHT, POD_WIDTH};
use crate::{ui, window};
use ene_platform_os::tray;
use gpui::{
    AppContext as _, Bounds, WindowBackgroundAppearance, WindowBounds, WindowDecorations,
    WindowKind, WindowOptions, point, px, size,
};
use tokio::sync::mpsc;

/// The smallest frame the pod will accept, set on the window itself.
const POD_MIN: (f32, f32) = (360., 188.);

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

/// The pod's window options for `kind`, opening at its bottom-right frame.
fn pod_options(kind: WindowKind, cx: &gpui::App) -> WindowOptions {
    WindowOptions {
        kind,
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Client),
        window_bounds: Some(WindowBounds::Windowed(pod_bounds(cx))),
        window_min_size: Some(size(px(POD_MIN.0), px(POD_MIN.1))),
        app_id: Some("ene-client".into()),
        is_movable: true,
        is_resizable: false,
        titlebar: None,
        focus: true,
        ..Default::default()
    }
}

/// A Wayland toplevel cannot place itself, so the compositor puts the pod where
/// it likes (sway centres it under Settings). Pin the pod to the bottom-right on
/// the layer shell where the compositor offers one.
#[cfg(target_os = "linux")]
fn pod_kind(cx: &gpui::App) -> WindowKind {
    if cx.compositor_name() == "Wayland" && crate::overlay::shell::wayland::layer_shell_available()
    {
        layer_shell_kind()
    } else {
        WindowKind::Floating
    }
}

#[cfg(windows)]
fn pod_kind(_: &gpui::App) -> WindowKind {
    WindowKind::PopUp
}

#[cfg(not(any(windows, target_os = "linux")))]
fn pod_kind(_: &gpui::App) -> WindowKind {
    WindowKind::Floating
}

/// The pod above ordinary windows at the bottom-right of the output, with the
/// gaps of [`pod_bounds`]. The surface grows upwards as the bubble resizes and
/// takes the keyboard only when clicked. A layer surface cannot be dragged.
#[cfg(target_os = "linux")]
fn layer_shell_kind() -> WindowKind {
    use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
    WindowKind::LayerShell(LayerShellOptions {
        namespace: "ene-companion-pod".into(),
        layer: Layer::Top,
        anchor: Anchor::BOTTOM | Anchor::RIGHT,
        margin: Some((px(0.), px(28.), px(64.), px(0.))),
        keyboard_interactivity: KeyboardInteractivity::OnDemand,
        ..Default::default()
    })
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
            let kind = pod_kind(cx);
            #[cfg(target_os = "linux")]
            let layered = matches!(kind, WindowKind::LayerShell(_));
            let result = gpui::open_window(pod_options(kind, cx), cx, move |win, cx| {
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
            });
            let Ok((handle, content)) = result else {
                tracing::error!("desktop window could not be opened");
                cx.quit();
                return;
            };
            #[cfg(target_os = "linux")]
            if layered {
                content.update(cx, |content, _| content.on_layer_shell());
            }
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
