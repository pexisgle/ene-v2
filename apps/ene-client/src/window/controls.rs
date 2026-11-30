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
    banner(window.notice.clone(), false, theme)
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
    banner(format!("未送信: {text}"), true, theme)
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
    banner("バックグラウンド作業を実行中です", true, theme)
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

fn banner(text: impl Into<gpui::SharedString>, danger: bool, theme: &Theme) -> gpui::Div {
    let (bg, fg) = if danger {
        (theme.danger_soft, theme.danger_fg)
    } else {
        (theme.amber_soft, theme.amber_fg)
    };
    div()
        .flex_shrink_0()
        .rounded(crate::ui::theme::radius::large())
        .bg(bg)
        .when(danger, |row| {
            row.border_1().border_color(theme.danger.alpha(0.35))
        })
        .when(!danger, gpui::Styled::w_full)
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
                .text_color(fg)
                .truncate()
                .child(text.into()),
        )
}

/// Asks the host to stop one background work session.
pub(super) fn stop_work(window: &mut Window, work_id: &str) {
    window.submit(Action::StopWork(w::StopRequest {
        mutation: mutation(0),
        id: work_id.to_owned(),
        ..Default::default()
    }));
}
