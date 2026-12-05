//! The docked pod: its panel shell, berry badge, tail dot and the status
//! strips that sit inside it, plus the root frame the pod window renders.
//!
//! Where the speech rides on the avatar in its own bubble window, the pod is a
//! fixed dock: the composer and badge alone, with the panel above them only
//! while it has something to show (history, approvals, setup, notices).

use super::*;
use crate::ui::widgets::{
    ButtonStyle, CircleButtonStyle, circle_icon_button, deferred, pill_button, window_drag_area,
};
use gpui::AnyElement;

/// The pod's frame for the current state.
pub(super) fn root_frame(window: &Window, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let onboarding = layout::onboarding_companion(window).is_some();
    div()
        .id("companion-pod")
        .key_context(POD_KEY_CONTEXT)
        .relative()
        .size_full()
        .bg(gpui::transparent_black())
        .font_family(resolve_ui_font_family(cx))
        .text_color(theme.ink)
        .p(px(14.))
        .v_flex()
        .justify_end()
        .gap(px(10.))
        .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
            this.open_settings(cx);
        }))
        .on_action(cx.listener(|this, _: &ToggleAutoMic, _, cx| {
            voice::toggle_auto_mic(this, cx);
        }))
        .on_action(cx.listener(|this, _: &StopOrCancel, _, cx| {
            voice::stop_or_cancel(this, cx);
        }))
        .when(layout::panel_shown(window), |this| {
            this.child(render_bubble_stage(window, cx))
        })
        .when(!layout::panel_shown(window), |this| {
            let state = layout::pod_status(window).state();
            this.child(
                div()
                    .h_flex()
                    .pl(px(16.))
                    .child(badge(window, state, &theme, false)),
            )
        })
        .children(chat::chips(window, &theme, cx))
        .child(composer::render_capsule_dock(window, onboarding, cx))
        .into_any_element()
}

/// The asymmetric bubble, its overlapping badge and the `12px` tail dot.
fn render_bubble_stage(window: &Window, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let setup = layout::onboarding_companion(window).is_some();
    let approvals = layout::approvals_pending(window);
    let fill = window.expanded || setup || approvals;
    let state = layout::pod_status(window).state();
    // A docked panel is not speech, so it has no tail; the head bubble does.
    let tail = !bubble::detached(window);
    let bubble = div()
        .w_full()
        .when(fill, |this| this.flex_1().min_h_0())
        .bg(theme.bg_surface)
        .border_2()
        .border_color(theme.border_float)
        .shadow(theme.float_shadow())
        .rounded(px(24.))
        .when(tail, |this| this.rounded_br(px(8.)))
        .px(px(16.))
        .pt(px(12.))
        .pb(px(12.))
        .v_flex()
        .gap(px(6.))
        .child(drag_strip(
            window.connected && window.expanded && !setup && !approvals,
            &theme,
        ))
        .when(!window.notice.is_empty(), |this| {
            this.child(notice_strip(window, &theme, cx))
        })
        .when_some(failed_draft(window), |this, text| {
            this.child(failed_draft_banner(&text, &theme, cx))
        })
        .child(bubble_body(window, &theme, cx));
    div()
        .relative()
        .w_full()
        .when(fill, |this| this.flex_1().min_h_0())
        .pt(px(14.))
        .v_flex()
        .gap(px(4.))
        .child(bubble)
        .when(tail, |this| this.child(tail_dot(&theme)))
        .child(badge(window, state, &theme, true))
        .into_any_element()
}

/// The body shown inside the bubble for the current state.
fn bubble_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    if !window.connected {
        return offline_body(window, theme, cx);
    }
    if layout::approvals_pending(window) {
        return approval_list(window, cx);
    }
    if let Some(companion) = layout::onboarding_companion(window) {
        return window
            .onboarding
            .render(&window.settings, companion, cx)
            .into_any_element();
    }

    chat::bubble_body(window, theme, cx)
}

fn offline_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let pod = cx.entity();
    let (title, detail) = if window.ever_connected {
        (
            "ホストとの接続が切れました",
            "ホストの起動と接続先を確認してください。自動で再接続します。",
        )
    } else {
        (
            "ホストへ接続しています",
            "ホストが応答すると、自動で会話画面に切り替わります。",
        )
    };
    div()
        .v_flex()
        .gap(px(8.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child(title),
        )
        .child(div().text_xs().text_color(theme.ink_muted).child(detail))
        .child(div().flex().flex_row().pt(px(2.)).child(pill_button(
            "pod-offline-settings",
            "ホスト接続を開く",
            ButtonStyle::new(Tone::Soft).icon(Icon::Plug),
            theme,
            move |_, cx| {
                pod.update(cx, |pod, cx| {
                    pod.show_connections(crate::settings::ConnectionPage::Host);
                    pod.open_settings(cx);
                });
            },
        )))
        .into_any_element()
}

/// The scrollable approval area, which never shares space with the composer.
fn approval_list(window: &Window, cx: &Context<Window>) -> AnyElement {
    let cards = approvals::render_approval_cards(window, cx);
    div()
        .v_flex()
        .gap(px(8.))
        .flex_1()
        .min_h_0()
        .id("approval-list")
        .overflow_y_scroll()
        .children(cards)
        .into_any_element()
}

/// The top drag strip: `18px` tall once the bubble holds history.
fn drag_strip(show_history: bool, theme: &Theme) -> gpui::Div {
    window_drag_area(
        div()
            .w_full()
            .h(if show_history { px(18.) } else { px(10.) })
            .h_flex()
            .justify_end(),
        false,
    )
    .when(show_history, |this| {
        this.child(
            div()
                .text_size(px(11.))
                .text_color(theme.ink_placeholder)
                .child("履歴"),
        )
    })
}

/// The draggable berry badge: overlapping the panel's top-left corner, or on
/// its own above the composer when the dock has no panel. Dragging it moves
/// the dock, which then stays where it was put.
fn badge(window: &Window, state: layout::PodState, theme: &Theme, floating: bool) -> gpui::Div {
    window_drag_area(
        div()
            .when(floating, |badge| badge.absolute().top(px(0.)).left(px(16.)))
            .cursor_grab()
            .px(px(12.))
            .py(px(4.))
            .rounded_full()
            .bg(theme.accent)
            .border_2()
            .border_color(theme.bg_surface)
            .text_color(theme.accent_fg)
            .text_xs()
            .font_weight(gpui::FontWeight::BOLD)
            .h_flex()
            .gap(px(5.))
            .child(icon(Icon::Sparkles, 12., theme.accent_fg))
            .child(div().size(px(6.)).rounded_full().bg(state.tint(theme)))
            .child(format!(
                "{} ・ {}",
                layout::companion_name(window),
                state.word()
            )),
        false,
    )
}

/// The `12px` tail dot below the bubble, with the rest of the row draggable.
fn tail_dot(theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .pr(px(12.))
        .items_center()
        .child(window_drag_area(div().flex_1().h(px(12.)), false))
        .child(
            div()
                .size(px(12.))
                .rounded_full()
                .bg(theme.bg_surface)
                .border_2()
                .border_color(theme.border_float)
                .shadow(theme.float_shadow()),
        )
}

/// The text of a send that has not reached the host, if any.
fn failed_draft(window: &Window) -> Option<String> {
    window
        .draft
        .as_ref()
        .filter(|draft| !draft.sending)
        .map(|draft| draft.input.clone())
}

/// The current notice as a dismissible strip inside the bubble.
fn notice_strip(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let dismiss = cx.entity();
    banner(window.notice.clone(), false, theme)
        .child(circle_icon_button(
            "pod-notice-dismiss",
            CircleButtonStyle::new(Icon::Close, "通知を閉じる", 20., 10.),
            theme,
            move |_, cx| {
                dismiss.update(cx, |this, cx| {
                    this.clear_notice();
                    cx.notify();
                });
            },
        ))
        .into_any_element()
}

/// A failed send, with retry and dismiss, above the composer.
fn failed_draft_banner(text: &str, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    banner(format!("未送信: {text}"), true, theme)
        .child(pill_button(
            "retry-draft",
            "再送信",
            ButtonStyle::new(Tone::Primary).icon(Icon::RefreshCw),
            theme,
            deferred(cx, |this, _, cx| chat::retry_draft(this, cx)),
        ))
        .child(pill_button(
            "dismiss-draft",
            "破棄",
            ButtonStyle::new(Tone::Ghost),
            theme,
            deferred(cx, |this, _, cx| chat::dismiss_draft(this, cx)),
        ))
        .into_any_element()
}

/// The emergency stop for background work, kept compact inside the bubble.
pub(super) fn stop_banner(work_id: String, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let pod = cx.entity();
    banner("バックグラウンド作業を実行中です", true, theme)
        .child(pill_button(
            "work-emergency-stop",
            "作業を停止",
            ButtonStyle::new(Tone::Danger).icon(Icon::CircleStop),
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
        .h_flex()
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
fn stop_work(window: &mut Window, work_id: &str) {
    window.submit(Action::StopWork(w::StopRequest {
        id: work_id.to_owned(),
        ..Default::default()
    }));
}
