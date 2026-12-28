//! Windows without a frame, which are there only where they draw something.
//!
//! Such a window is as large as it may ever have to be and never changes its
//! size. What it draws is laid out in it like anything else, and the rest of it
//! is as good as not there: clicks reach whatever is behind.

use anyhow::{Result, anyhow};
#[cfg(any(windows, target_os = "linux"))]
use ene_platform_os::window::OwnWindow;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Div, Empty, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, Styled as _, Task,
    Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowDecorations,
    WindowKind, WindowOptions,
    base::{Root, RootPlugin},
    canvas,
    component::window_paddings,
    div, px, transparent_black,
};

/// How far the shadow of what a window draws reaches.
const SHADOW: Pixels = px(16.);

/// Opens a window at `bounds`, above the others, which draws nothing by itself.
pub(crate) fn open<V: Render>(
    title: &'static str,
    bounds: Bounds<Pixels>,
    focus: bool,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> Task<Result<(AnyWindowHandle, Entity<V>)>> {
    let options = WindowOptions {
        kind: if cfg!(windows) {
            WindowKind::PopUp
        } else {
            WindowKind::Floating
        },
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Client),
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        app_id: Some("ene-client".into()),
        is_resizable: false,
        titlebar: None,
        focus,
        ..Default::default()
    };
    Root::register_plugin(cx, |_, _| Frameless);
    let opening = cx.open_window(options, move |window, cx| {
        window.set_window_title(title);
        let view = cx.new(|cx| build(window, cx));
        cx.new(|cx| Root::new(view, window, cx).bg(transparent_black()))
    });
    cx.spawn(async move |cx| {
        let window = opening.await?;
        let view = window.read_with(cx, |root, _| root.view().clone())?;
        let view = view.downcast().map_err(|_| anyhow!("another view"))?;
        Ok((window.into(), view))
    })
}

/// Takes off the frame the library puts around every window on Linux, a line and
/// its shadow. What never changes its size needs none to be resized by.
struct Frameless;

impl Render for Frameless {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

impl RootPlugin for Frameless {
    fn decorate(
        &self,
        framed: AnyElement,
        _: &Root,
        window: &mut Window,
        _: &mut App,
    ) -> impl IntoElement {
        if window.is_resizable() {
            return framed;
        }
        let size = window.viewport_size();
        let frame = window_paddings(window).map(|shadow| *shadow + px(1.));
        // Everything stays where it is, and only what is inside the line is drawn.
        let framed = div()
            .absolute()
            .top(-frame.top)
            .left(-frame.left)
            .w(size.width)
            .h(size.height)
            .child(framed);
        let inside = div()
            .absolute()
            .top(frame.top)
            .right(frame.right)
            .bottom(frame.bottom)
            .left(frame.left)
            .overflow_hidden()
            .child(framed);
        div().size_full().child(inside).into_any_element()
    }
}

/// Added to a box, this has the window be there where the box is drawn, and
/// nowhere else. It takes no room.
pub(crate) fn here() -> impl IntoElement {
    let follow = |drawn, window: &mut Window, cx: &mut App| exist_only_in(drawn, window, cx);
    canvas(follow, |_, (), _, _| {}).absolute().inset_0()
}

fn exist_only_in(drawn: Bounds<Pixels>, window: &Window, cx: &App) {
    let area = if drawn.is_empty() {
        drawn
    } else {
        drawn.dilate(SHADOW)
    };
    // Wayland is asked through GPUI, the others by ourselves.
    window.set_input_region(Some(&[area]));
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(native) = OwnWindow::of(window) {
        let scale = window.scale_factor();
        let pixels = |length: Pixels| f32::from(length * scale).round() as i32;
        let area = ene_platform_os::Bounds {
            x: pixels(area.left()),
            y: pixels(area.top()),
            width: pixels(area.size.width).unsigned_abs(),
            height: pixels(area.size.height).unsigned_abs(),
        };
        // The window's own procedure answers, and it needs the app that is
        // being drawn right now.
        cx.spawn(async move |_| native.exist_only_in(area)).detach();
    }
}

/// Lets a person move the window by what `handle` draws.
pub(crate) fn drags(handle: Div) -> Div {
    let handle = handle
        .cursor_grab()
        .window_control_area(WindowControlArea::Drag);
    // Only Windows asks where a window is dragged; the others are told.
    #[cfg(not(windows))]
    let handle = handle.on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
        window.start_window_move();
    });
    handle
}
