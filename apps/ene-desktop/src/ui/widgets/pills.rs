//! Status pills and the window drag handle shared by the pod chrome.

use crate::ui::theme::Theme;
use gpui::component::tag::Tag;
use gpui::prelude::*;
use gpui::{AnyElement, Hsla, IntoElement, SharedString, div, px};
#[cfg(not(windows))]
use gpui::{MouseButton, MouseDownEvent, Window};

/// Status pill with an optional live dot indicator.
pub(crate) fn status_pill(
    label: impl Into<SharedString>,
    dot: Option<Hsla>,
    bg: Hsla,
    fg: Hsla,
) -> AnyElement {
    Tag::custom(bg, fg, gpui::transparent_black())
        .rounded_full()
        .flex_none()
        .gap(px(5.))
        .font_weight(gpui::FontWeight::BOLD)
        .when_some(dot, |tag, color| {
            tag.child(div().size(px(6.)).rounded_full().bg(color))
        })
        .child(label.into())
        .into_any_element()
}

/// Strawberry-milk tag pill for connection and capability kinds.
pub(crate) fn kind_pill(label: impl Into<SharedString>, theme: &Theme) -> AnyElement {
    status_pill(label, None, theme.bg_milk, theme.ink_muted)
}

/// Marks a container as a draggable window handle across platforms.
///
/// Windows uses `WindowControlArea::Drag` in `WM_NCHITTEST`, while the Wayland
/// and X11 backends leave `on_hit_test_window_control` empty and expect an
/// explicit `window.start_window_move()` on left mouse-down. A double click on
/// the handle zooms when `double_click_zoom` is set.
pub(crate) fn window_drag_area(div: gpui::Div, double_click_zoom: bool) -> gpui::Div {
    let div = div.window_control_area(gpui::WindowControlArea::Drag);
    #[cfg(not(windows))]
    let div = div.on_mouse_down(
        MouseButton::Left,
        move |event: &MouseDownEvent, window: &mut Window, _cx: &mut gpui::App| {
            if double_click_zoom && event.click_count == 2 {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        },
    );
    #[cfg(windows)]
    let _discarded = double_click_zoom;
    div
}
