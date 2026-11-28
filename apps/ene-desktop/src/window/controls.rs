use super::*;

pub(super) fn voice_controls(window: &Window, cx: &Context<Window>) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let auto = window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.automatic.load(Ordering::Relaxed));
    let holding = window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.held.load(Ordering::Relaxed));
    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_2()
        .child(
            div()
                .id("hold-mic")
                .px_3()
                .py_1p5()
                .rounded_lg()
                .border_1()
                .border_color(if holding { theme.accent } else { theme.border })
                .bg(if holding {
                    theme.accent
                } else {
                    theme.bg_surface
                })
                .text_color(if holding { theme.accent_fg } else { theme.ink })
                .text_sm()
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .child(icon(
                    Icon::Mic,
                    14.,
                    if holding {
                        theme.accent_fg
                    } else {
                        theme.accent
                    },
                ))
                .child(if holding {
                    "録音中（離して送信）"
                } else {
                    "押して話す"
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.holding(true, cx)),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.holding(false, cx)),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.holding(false, cx)),
                ),
        )
        .when(holding, |row| {
            row.child(
                Button::new("cancel-ptt")
                    .label("取消")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_ptt(cx))),
            )
        })
        .child(
            Button::new("auto")
                .label(if auto {
                    "自動マイク オン"
                } else {
                    "自動マイク"
                })
                .when(auto, Button::primary)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_auto_mic(cx))),
        )
        .child(
            Button::new("speaker")
                .label(if window.local.speaker {
                    "音声 オン"
                } else {
                    "音声 オフ"
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_speaker();
                    cx.notify();
                })),
        )
        .child(
            Button::new("stop")
                .label("停止")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.playback.clear();
                    this.submit(Action::Stop(w::StopRequest {
                        mutation: mutation(0),
                        id: this.companion.clone(),
                        ..Default::default()
                    }));
                    cx.notify();
                })),
        )
}

pub(super) fn failed_draft_banner(text: &str, cx: &Context<Window>) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    div()
        .flex_shrink_0()
        .rounded_lg()
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .px_3()
        .py_2()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme.danger_fg)
                .flex_1()
                .child(format!("未送信: {text}")),
        )
        .child(
            div()
                .flex()
                .gap_1()
                .child(
                    Button::new("retry-draft")
                        .label("再送信")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.retry_draft(cx))),
                )
                .child(
                    Button::new("dismiss-draft")
                        .label("破棄")
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_draft(cx))),
                ),
        )
}

pub(super) fn running_work_banner(running: Vec<String>, cx: &Context<Window>) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    div()
        .flex_shrink_0()
        .rounded_lg()
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .px_3()
        .py_2()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(theme.danger_fg)
                .child("バックグラウンド作業を実行中です"),
        )
        .child(
            Button::new("work-emergency-stop")
                .label("作業を停止")
                .danger()
                .on_click(cx.listener(move |this, _, _, cx| {
                    for id in &running {
                        this.submit(Action::StopWork(w::StopRequest {
                            mutation: mutation(0),
                            id: id.clone(),
                            ..Default::default()
                        }));
                    }
                    cx.notify();
                })),
        )
}
