//! What a pod window painted, and letting every other click through.
//!
//! The pod and the speech bubble are larger than what they draw: the margins
//! carry the shadow of their panels and the dock leaves the space above it
//! empty. Windows still delivers clicks aimed at those empty places to the
//! window, so the boxes painted in the last frame decide where the window keeps
//! hit-testing and where clicks reach the application underneath.

use super::*;
use gpui::{AnyElement, Bounds, IntoElement as _, Styled as _};
use std::{cell::RefCell, rc::Rc, time::Duration};

/// How often the cursor is checked while the window is on screen.
const POLL: Duration = Duration::from_millis(30);
/// A hidden window cannot be clicked, so it is checked rarely.
const HIDDEN_POLL: Duration = Duration::from_millis(250);

/// The pod's native window, where the platform offers one to adjust.
///
/// X11 has no cheap way to make part of a window transparent to the pointer and
/// Wayland leaves it to the compositor, so both keep the whole window clickable.
#[cfg(windows)]
pub(super) type NativeWindow = ene_platform_os::window::PodWindow;

#[cfg(not(windows))]
#[derive(Clone, Copy)]
pub(super) struct NativeWindow;

#[cfg(not(windows))]
impl NativeWindow {
    pub(super) fn for_window(_: &GpuiWindow) -> Option<Self> {
        None
    }

    pub(super) fn anchor_near(self, _: [i32; 2], _: [i32; 2]) -> Option<bool> {
        None
    }

    pub(super) fn set_shown(self, _: bool) {}

    pub(super) fn click_through_outside(self, _: &[[i32; 4]]) {}

    pub(super) fn set_click_through(self, _: bool) {}
}

/// The boxes one frame painted, in window pixels.
#[derive(Clone, Default)]
pub(super) struct Painted(Rc<RefCell<Vec<Bounds<gpui::Pixels>>>>);

impl Painted {
    /// Forgets the last frame, before the next one records itself.
    pub(super) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    /// Records the box of the container it is added to, without taking space.
    pub(super) fn cover(&self) -> AnyElement {
        let painted = self.clone();
        gpui::canvas(move |bounds, _, _| painted.record(bounds), |_, _, _, _| {})
            .absolute()
            .inset_0()
            .into_any_element()
    }

    /// Records one painted box, ignoring boxes that cover no pixel.
    fn record(&self, bounds: Bounds<gpui::Pixels>) {
        if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
            self.0.borrow_mut().push(bounds);
        }
    }

    /// The boxes in physical pixels from the window's client corner.
    fn device_rects(&self, scale: f32) -> Vec<[i32; 4]> {
        let device = |length: gpui::Pixels| (f32::from(length) * scale).round() as i32;
        self.0
            .borrow()
            .iter()
            .map(|bounds| {
                [
                    device(bounds.origin.x),
                    device(bounds.origin.y),
                    device(bounds.size.width),
                    device(bounds.size.height),
                ]
            })
            .collect()
    }
}

/// Lets clicks on the parts of `window` that `painted` did not draw reach the
/// window below, while everything it did paint stays clickable.
///
/// `whole` keeps the entire window clickable while a transient layer of GPUI's
/// own is open, such as a dropdown inside the menu: those layers paint boxes
/// this module never sees.
///
/// The cursor is polled rather than read from mouse events, because a window
/// that lets clicks through is sent none. Every check runs between GPUI
/// updates: the native call reaches the window procedure, whose answer borrows
/// the app that a running update already holds.
pub(super) fn track<V: 'static>(
    cx: &mut Context<V>,
    window: &GpuiWindow,
    painted: Painted,
    visible: impl Fn(&V) -> bool + 'static,
    whole: impl Fn(&V) -> bool + 'static,
) {
    let Some(native) = NativeWindow::for_window(window) else {
        return;
    };
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let checked = this.update_in(cx, |this, window, _| {
                let shown = visible(this) && window.is_visible();
                (
                    shown,
                    whole(this),
                    painted.device_rects(window.scale_factor()),
                )
            });
            let Ok((shown, whole, content)) = checked else {
                break;
            };
            if shown && !whole {
                native.click_through_outside(&content);
            } else {
                // A hidden window, or a layer whose boxes are not recorded,
                // keeps its whole area clickable.
                native.set_click_through(false);
            }
            let wait = if shown { POLL } else { HIDDEN_POLL };
            cx.background_executor().timer(wait).await;
        }
    })
    .detach();
}

/// Runs a native window change once the current update has ended.
///
/// A native move, resize or show calls the window procedure synchronously, and
/// GPUI answers that by borrowing the app the running update already holds, so
/// the answer is dropped and its layout keeps the old frame. Waiting for the
/// next task instead lets the answer through.
pub(super) fn after_update<V: 'static>(
    cx: &mut Context<V>,
    window: &GpuiWindow,
    native: impl FnOnce() + 'static,
) {
    cx.spawn_in(window, async move |_, _| native()).detach();
}
