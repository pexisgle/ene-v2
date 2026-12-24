//! What one part of the desktop keeps in a `watch` channel and others follow.

use gpui::Context;
use tokio::sync::watch;

/// Changes `state` to `next`, and wakes whoever follows it if that is new.
pub(crate) fn set<T: PartialEq>(state: &watch::Sender<T>, next: T) {
    state.send_if_modified(|now| {
        let new = *now != next;
        *now = next;
        new
    });
}

/// Draws a view again whenever `state` changes.
pub(crate) fn follow<V: 'static, T: Send + Sync + 'static>(
    mut state: watch::Receiver<T>,
    cx: &Context<V>,
) {
    cx.spawn(async move |view, cx| {
        while state.changed().await.is_ok() {
            if view.update(cx, |_, cx| cx.notify()).is_err() {
                return;
            }
        }
    })
    .detach();
}
