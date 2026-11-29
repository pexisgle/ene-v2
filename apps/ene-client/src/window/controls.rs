//! Status strips inside the bubble: notices, unsent drafts and the work stop.

use super::*;
use crate::ui::widgets::{ButtonStyle, CircleButtonStyle, circle_icon_button, pill_button};

/// The current notice as a dismissible strip inside the bubble.
pub(super) fn notice_strip(
    window: &Window,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let dismiss = cx.entity();
    div()
        .w_full()
        .flex_shrink_0()
        .rounded(crate::ui::theme::radius::large())
        .bg(theme.amber_soft)
        .px(px(10.))
        .py(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.amber_fg)
                .truncate()
                .child(window.notice.clone()),
        )
        .child(circle_icon_button(
            "pod-notice-dismiss",
            CircleButtonStyle::new(Icon::Close, 20., 10.),
            theme,
            move |_, cx| {
                dismiss.update(cx, |this, cx| {
                    this.notice.clear();
                    cx.notify();
                });
            },
        ))
        .into_any_element()
}

/// A failed send, with retry and dismiss, above the composer.
pub(super) fn failed_draft_banner(
    text: &str,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let retry = cx.entity();
    let discard = cx.entity();
    div()
        .flex_shrink_0()
        .rounded(crate::ui::theme::radius::large())
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger.alpha(0.35))
        .px(px(10.))
        .py(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.danger_fg)
                .truncate()
                .child(format!("未送信: {text}")),
        )
        .child(pill_button(
            "retry-draft",
            "再送信",
            ButtonStyle::new(Tone::Primary).icon(Icon::Refresh),
            theme,
            move |_, cx| {
                retry.update(cx, chat::retry_draft);
            },
        ))
        .child(pill_button(
            "dismiss-draft",
            "破棄",
            ButtonStyle::new(Tone::Ghost),
            theme,
            move |_, cx| {
                discard.update(cx, chat::dismiss_draft);
            },
        ))
        .into_any_element()
}

/// The emergency stop for background work, kept compact inside the bubble.
pub(super) fn stop_banner(
    work_id: String,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let pod = cx.entity();
    div()
        .flex_shrink_0()
        .rounded(crate::ui::theme::radius::large())
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger.alpha(0.35))
        .px(px(10.))
        .py(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.danger_fg)
                .truncate()
                .child("バックグラウンド作業を実行中です"),
        )
        .child(pill_button(
            "work-emergency-stop",
            "作業を停止",
            ButtonStyle::new(Tone::Danger).icon(Icon::Stop),
            theme,
            move |_, cx| {
                let work_id = work_id.clone();
                pod.update(cx, |this, _| stop_work(this, &work_id));
            },
        ))
        .into_any_element()
}

/// Asks the host to stop one background work session.
pub(super) fn stop_work(window: &mut Window, work_id: &str) {
    window.submit(Action::StopWork(w::StopRequest {
        mutation: mutation(0),
        id: work_id.to_owned(),
        ..Default::default()
    }));
}
