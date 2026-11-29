//! The floating speech bubble: asymmetric shell, berry badge and tail dot.

use super::*;
use crate::ui::widgets::{ButtonStyle, pill_button, window_drag_area};
use gpui::AnyElement;

/// The asymmetric bubble, its overlapping badge and the `12px` tail dot.
pub(super) fn render_bubble_stage(window: &Window, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let fill = window.expanded
        || layout::onboarding_companion(window).is_some()
        || layout::approvals_pending(window);
    let status = layout::pod_status(window);
    let bubble = div()
        .w_full()
        .when(fill, |this| this.flex_1().min_h_0())
        .bg(theme.bg_surface)
        .border_2()
        .border_color(theme.border_float)
        .shadow(theme.float_shadow())
        .rounded_tl(px(24.))
        .rounded_tr(px(24.))
        .rounded_bl(px(if window.tail_left { 8. } else { 24. }))
        .rounded_br(px(if window.tail_left { 24. } else { 8. }))
        .px(px(16.))
        .pt(px(12.))
        .pb(px(12.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(drag_strip(fill, &theme))
        .when(!window.notice.is_empty(), |this| {
            this.child(controls::notice_strip(window, &theme, cx))
        })
        .when_some(failed_draft(window), |this, text| {
            this.child(controls::failed_draft_banner(&text, &theme, cx))
        })
        .child(bubble_body(window, &theme, cx));
    div()
        .relative()
        .w_full()
        .when(fill, |this| this.flex_1().min_h_0())
        .pt(px(14.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(bubble)
        .child(tail_dot(window.tail_left, &theme))
        .child(badge(window, status, &theme))
        .into_any_element()
}

/// The body shown inside the bubble for the current state.
fn bubble_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    if !window.connected {
        return offline_body(window, theme, cx);
    }
    if layout::approvals_pending(window) {
        return approval_list(window, theme, cx);
    }
    if let Some(companion) = layout::onboarding_companion(window) {
        return window
            .onboarding
            .render(
                &window.settings.data,
                &window.settings.models,
                companion,
                cx,
            )
            .into_any_element();
    }

    chat::bubble_body(window, theme, cx)
}

fn offline_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let pod = cx.entity();
    let (title, detail) = if window.ever_connected {
        (
            "ホストとの接続が切れました",
            "再接続すると会話を続けられます。",
        )
    } else {
        ("ホストへ接続しています", "ene-host の起動を待っています。")
    };
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child(title),
        )
        .child(div().text_xs().text_color(theme.ink_muted).child(detail))
        .when_some(failed_draft(window), |this, text| {
            this.child(controls::failed_draft_banner(&text, theme, cx))
        })
        .child(div().flex().flex_row().pt(px(2.)).child(pill_button(
            "pod-offline-settings",
            "接続を確認",
            ButtonStyle::new(Tone::Soft).icon(Icon::Plug),
            theme,
            move |_, cx| {
                pod.update(cx, Window::open_settings);
            },
        )))
        .into_any_element()
}

/// The scrollable approval area, which never shares space with the composer.
fn approval_list(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let cards = approvals::render_approval_cards(window, cx);
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .flex_1()
        .min_h_0()
        .id("approval-list")
        .overflow_y_scroll()
        .when_some(failed_draft(window), |this, text| {
            this.child(controls::failed_draft_banner(&text, theme, cx))
        })
        .children(cards)
        .into_any_element()
}

/// The top drag strip: `18px` tall once the bubble holds history.
fn drag_strip(fill: bool, theme: &Theme) -> gpui::Div {
    window_drag_area(
        div()
            .w_full()
            .h(if fill { px(18.) } else { px(10.) })
            .flex()
            .flex_row()
            .items_center()
            .justify_end(),
        false,
    )
    .when(fill, |this| {
        this.child(
            div()
                .text_size(px(11.))
                .text_color(theme.ink_placeholder)
                .child("履歴"),
        )
    })
}

/// The draggable berry badge overlapping the bubble's top-left corner.
fn badge(window: &Window, status: layout::PodStatus, theme: &Theme) -> gpui::Div {
    window_drag_area(
        div()
            .absolute()
            .top(px(0.))
            .left(px(16.))
            .px(px(12.))
            .py(px(4.))
            .rounded_full()
            .bg(theme.accent)
            .border_2()
            .border_color(theme.bg_surface)
            .text_color(theme.accent_fg)
            .text_xs()
            .font_weight(gpui::FontWeight::BOLD)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .child(icon(Icon::Sparkles, 12., theme.accent_fg))
            .child(div().size(px(6.)).rounded_full().bg(status.tint(theme)))
            .child(format!(
                "{} ・ {}",
                layout::companion_name(window),
                status.label()
            )),
        false,
    )
}

/// The `12px` tail dot below the bubble, with the rest of the row draggable.
fn tail_dot(left: bool, theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .when(left, |row| row.flex_row_reverse().pl(px(12.)))
        .when(!left, |row| row.pr(px(12.)))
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

/// Keeps the pod above other windows without stealing focus.
pub(super) fn ensure_topmost() {
    #[cfg(windows)]
    if let Some(pod) = ene_platform_os::window::PodWindow::current() {
        pod.keep_topmost();
    }
}

/// The text of a send that has not reached the host, if any.
pub(super) fn failed_draft(window: &Window) -> Option<String> {
    window
        .draft
        .as_ref()
        .filter(|draft| !draft.sending)
        .map(|draft| draft.input.clone())
}
