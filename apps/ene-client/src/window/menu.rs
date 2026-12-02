//! The controls popover opened by the orb beside the composer.

use super::*;
use crate::ui::widgets::{ButtonStyle, pill_button};
use gpui::{Anchor, AnyElement, base::Popover};

pub(super) fn popover(
    window: &Window,
    theme: &Theme,
    cx: &Context<Window>,
    trigger: AnyElement,
) -> Popover {
    let pod = cx.entity();
    Popover::new("pod-controls")
        .anchor(Anchor::BottomRight)
        .offset(px(10.))
        .open(window.menu_open)
        .on_open_change(move |open, _, cx| {
            pod.update(cx, |this, cx| {
                this.menu_open = *open;
                cx.notify();
            });
        })
        .trigger_with(move |_, _, _| trigger)
        .when(window.menu_open, |popover| {
            let content = render_menu(window, theme, cx);
            popover.content(move |_, _, _| content)
        })
}

fn render_menu(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .id("pod-menu-popover")
        .w(px(268.))
        .occlude()
        .rounded(crate::ui::theme::radius::orb())
        .border_2()
        .border_color(theme.border_float)
        .bg(theme.bg_surface)
        .shadow(theme.float_shadow())
        .p(px(10.))
        .v_flex()
        .gap(px(6.))
        .child(mode_row(window, theme, cx))
        .child(companion_rows(window, theme, cx))
        .child(toggle_rows(window, theme, cx))
        .children(avatar_rows(window, theme, cx))
        .child(nav_rows(window, theme, cx))
        .into_any_element()
}

fn mode_row(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let pod = cx.entity();
    let expanded = window.expanded;
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .child(pill_button(
            "pod-mode-toggle",
            if expanded {
                "ミニに戻す"
            } else {
                "履歴を表示"
            },
            ButtonStyle::new(Tone::Primary).icon(if expanded {
                Icon::Minimize2
            } else {
                Icon::Maximize2
            }),
            theme,
            move |window, cx| {
                pod.update(cx, |this, cx| {
                    this.expanded = !expanded;
                    this.menu_open = false;
                    let desired = layout::desired_size(this);
                    layout::apply_size(this, desired, window, cx);
                    cx.notify();
                });
            },
        ))
}

fn companion_rows(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let rows = window.snapshot.companions.iter().map(|companion| {
        let active = companion.id == window.companion;
        let palette = companion_palette(&companion.id);
        let pod = cx.entity();
        let id = companion.id.clone();
        div()
            .id(gpui::SharedString::from(format!(
                "pod-roster-{}",
                companion.id
            )))
            .flex_1()
            .min_w_0()
            .px(px(10.))
            .py(px(5.))
            .rounded_full()
            .cursor_pointer()
            .border_1()
            .border_color(if active { palette.ring } else { theme.border })
            .bg(if active { palette.bg } else { theme.bg_surface })
            .text_color(if active { palette.fg } else { theme.ink_muted })
            .text_xs()
            .font_weight(if active {
                gpui::FontWeight::BOLD
            } else {
                gpui::FontWeight::NORMAL
            })
            .truncate()
            .child(companion.name.clone())
            .on_click(move |_, _, cx| {
                let id = id.clone();
                pod.update(cx, |this, cx| this.select_companion(id, cx));
            })
    });
    div()
        .v_flex()
        .gap(px(4.))
        .pt(px(4.))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme.ink_placeholder)
                .child("コンパニオン"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(4.))
                .children(rows),
        )
}

fn toggle_rows(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let auto = voice::auto_mic(window);
    let speaker = window.local.speaker;
    let mic = cx.entity();
    let output = cx.entity();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .pt(px(4.))
        .border_t_1()
        .border_color(theme.border)
        .child(pill_button(
            "pod-auto-mic",
            if auto {
                "自動マイク オン"
            } else {
                "自動マイク"
            },
            ButtonStyle::new(if auto { Tone::Mint } else { Tone::Ghost }).icon(Icon::Mic),
            theme,
            move |_, cx| {
                mic.update(cx, voice::toggle_auto_mic);
            },
        ))
        .child(pill_button(
            "pod-speaker",
            if speaker {
                "音声 オン"
            } else {
                "音声 オフ"
            },
            ButtonStyle::new(if speaker { Tone::Mint } else { Tone::Ghost }).icon(if speaker {
                Icon::Volume2
            } else {
                Icon::VolumeX
            }),
            theme,
            move |_, cx| {
                output.update(cx, |this, cx| {
                    voice::toggle_speaker(this);
                    cx.notify();
                });
            },
        ))
}

fn avatar_rows(window: &Window, theme: &Theme, cx: &Context<Window>) -> Option<gpui::Div> {
    if window.companion.is_empty()
        || !window
            .renderer
            .as_ref()
            .is_some_and(crate::overlay::renderer::Renderer::available)
    {
        return None;
    }
    let companion = window
        .snapshot
        .companions
        .iter()
        .find(|row| row.id == window.companion)?;
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .pt(px(4.))
        .border_t_1()
        .border_color(theme.border);
    for (id, label, step) in [
        ("pod-avatar-smaller", "小さく", -10.0),
        ("pod-avatar-larger", "大きく", 10.0),
    ] {
        let pod = cx.entity();
        let companion = companion.id.clone();
        row = row.child(pill_button(
            id,
            label,
            ButtonStyle::new(Tone::Ghost),
            theme,
            move |_, cx| {
                pod.update(cx, |this, cx| {
                    resize_companion(this, &companion, step);
                    cx.notify();
                });
            },
        ));
    }
    let pod = cx.entity();
    Some(row.child(pill_button(
        "pod-avatar-center",
        "位置を戻す",
        ButtonStyle::new(Tone::Ghost),
        theme,
        move |_, cx| pod.update(cx, |this, _| this.center_avatar()),
    )))
}

fn resize_companion(window: &mut Window, id: &str, step: f32) {
    let Some(mut companion) = window
        .snapshot
        .companions
        .iter()
        .find(|row| row.id == id)
        .cloned()
    else {
        return;
    };
    let mut avatar = std::mem::take(&mut companion.avatar_override)
        .into_option()
        .unwrap_or_default();
    let current = avatar.size_percent.unwrap_or(window.local.avatar_scale);
    let next = (current + step).clamp(50.0, 200.0);
    if next != current {
        avatar.size_percent = Some(next);
        companion.avatar_override = Some(avatar).into();
        window.submit(Action::PutCompanion(w::CompanionChange {
            mutation: mutation(companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        }));
    }
}

fn nav_rows(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let settings = cx.entity();
    let hide = cx.entity();
    let muted = window.voice.muted;
    let mute = cx.entity();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .pt(px(4.))
        .border_t_1()
        .border_color(theme.border)
        .child(pill_button(
            "pod-mute",
            if muted {
                "ミュート中"
            } else {
                "ミュート"
            },
            ButtonStyle::new(if muted { Tone::Danger } else { Tone::Ghost }).icon(if muted {
                Icon::MicOff
            } else {
                Icon::Mic
            }),
            theme,
            move |_, cx| {
                mute.update(cx, Window::toggle_microphone_mute);
            },
        ))
        .child(pill_button(
            "pod-settings",
            "設定",
            ButtonStyle::new(Tone::Ghost).icon(Icon::Settings),
            theme,
            move |_, cx| {
                settings.update(cx, Window::open_settings);
            },
        ))
        .child(pill_button(
            "pod-hide",
            "隠す",
            ButtonStyle::new(Tone::Ghost).icon(Icon::Close),
            theme,
            move |window, cx| {
                hide.update(cx, |this, cx| {
                    this.hide_pod(window);
                    cx.notify();
                });
            },
        ))
}
