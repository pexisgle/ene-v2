//! The controls popover opened by the orb beside the composer.

use super::*;
use crate::ui::{
    dropdown::{Choice, Picker},
    widgets::{CircleButtonStyle, circle_icon_button, deferred},
};
use gpui::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    switch::Switch,
};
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
    let expanded = window.expanded;
    let pod = cx.entity();
    let menu = div()
        .id("pod-menu-scroll")
        .w_full()
        .max_h(px(330.))
        .overflow_y_scroll()
        .v_flex()
        .gap(px(3.))
        .children(companion_picker(window, cx))
        .child(menu_link(
            "pod-mode-toggle",
            if expanded {
                "ミニに戻す"
            } else {
                "履歴を表示"
            },
            if expanded {
                Icon::Minimize2
            } else {
                Icon::Maximize2
            },
            theme,
            move |window, cx| {
                pod.update(cx, |this, cx| {
                    this.expanded = !expanded;
                    this.menu_open = false;
                    layout::apply_size(this, layout::desired_size(this), window, cx);
                    cx.notify();
                })
            },
        ))
        .child(
            div()
                .w_full()
                .flex_none()
                .border_t_1()
                .border_color(theme.border)
                .pt(px(4.))
                .child(sound_switch(
                    "pod-auto-mic",
                    "マイクの自動検出",
                    voice::auto_mic(window),
                    theme,
                    deferred(cx, |this, _, cx| voice::toggle_auto_mic(this, cx)),
                ))
                .child(sound_switch(
                    "pod-mute",
                    "マイクをミュート",
                    window.voice.muted,
                    theme,
                    deferred(cx, |this, _, cx| this.toggle_microphone_mute(cx)),
                ))
                .child(sound_switch(
                    "pod-speaker",
                    "読み上げ",
                    window.local.speaker,
                    theme,
                    deferred(cx, |this, _, cx| {
                        voice::toggle_speaker(this);
                        cx.notify();
                    }),
                )),
        )
        .children(avatar_controls(window, theme, cx))
        .child(
            div()
                .w_full()
                .flex_none()
                .border_t_1()
                .border_color(theme.border)
                .pt(px(4.))
                .child(menu_link(
                    "pod-settings",
                    "設定を開く",
                    Icon::Settings,
                    theme,
                    deferred(cx, |this, _, cx| this.open_settings(cx)),
                ))
                .child(menu_link(
                    "pod-hide",
                    "対話ポッドを隠す",
                    Icon::Close,
                    theme,
                    deferred(cx, |this, window, cx| {
                        this.hide_pod(window);
                        cx.notify();
                    }),
                )),
        );
    div()
        .id("pod-menu-popover")
        .w(px(258.))
        .occlude()
        .rounded(crate::ui::theme::radius::orb())
        .border_2()
        .border_color(theme.border_float)
        .bg(theme.bg_surface)
        .shadow(theme.float_shadow())
        .p(px(8.))
        .child(menu)
        .into_any_element()
}

fn menu_link(
    id: &'static str,
    label: &'static str,
    kind: Icon,
    theme: &Theme,
    press: impl Fn(&mut GpuiWindow, &mut App) + 'static,
) -> impl IntoElement {
    Button::new(id)
        .ghost()
        .small()
        .w_full()
        .flex_none()
        .h(px(30.))
        .accessibility_label(label)
        .child(
            div()
                .flex_1()
                .h_flex()
                .gap(px(8.))
                .child(icon(kind, 14., theme.ink_muted))
                .child(label),
        )
        .on_click(move |_, window, cx| press(window, cx))
}

fn sound_switch(
    id: &'static str,
    label: &'static str,
    checked: bool,
    theme: &Theme,
    press: impl Fn(&mut GpuiWindow, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .w_full()
        .h(px(28.))
        .px(px(8.))
        .h_flex()
        .justify_between()
        .child(div().text_sm().child(label))
        .child(
            Switch::new(id)
                .checked(checked)
                .color(theme.mint)
                .accessibility_label(label)
                .on_change(move |_, window, cx| press(window, cx)),
        )
}

fn companion_picker(window: &Window, cx: &Context<Window>) -> Option<AnyElement> {
    let companions = &window.snapshot.companions;
    let first = companions.first()?;
    if companions.len() == 1 && first.id == window.companion {
        let palette = companion_palette(&first.id);
        return Some(
            div()
                .w_full()
                .flex_none()
                .px(px(8.))
                .h(px(30.))
                .h_flex()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(22.))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(palette.ring)
                        .bg(palette.bg)
                        .child(icon(Icon::Heart, 12., palette.fg)),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .truncate()
                        .child(first.name.clone()),
                )
                .into_any_element(),
        );
    }
    let pod = cx.entity();
    Some(
        Picker {
            id: "pod-companion-picker",
            selected: window.companion.clone(),
            placeholder: "コンパニオンを選ぶ",
            choices: companions
                .iter()
                .map(|c| Choice {
                    value: c.id.clone(),
                    label: c.name.clone(),
                    detail: None,
                })
                .collect(),
            on_select: move |id, _, cx: &mut App| {
                pod.update(cx, |this, cx| this.select_companion(id, cx))
            },
        }
        .into_any_element(),
    )
}

fn avatar_controls(window: &Window, theme: &Theme, cx: &Context<Window>) -> Option<gpui::Div> {
    if !window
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
        .find(|c| c.id == window.companion)?;
    let scale = companion
        .avatar_override
        .size_percent
        .unwrap_or(window.local.avatar_scale);
    let step_button = |button_id, label, kind, step| {
        let id = companion.id.clone();
        circle_icon_button(
            button_id,
            CircleButtonStyle::new(kind, label, 26., 12.).enabled(if step < 0. {
                scale > 50.
            } else {
                scale < 200.
            }),
            theme,
            deferred(cx, move |this, _, cx| {
                resize_companion(this, &id, step);
                cx.notify();
            }),
        )
    };
    Some(
        div()
            .w_full()
            .flex_none()
            .v_flex()
            .border_t_1()
            .border_color(theme.border)
            .pt(px(4.))
            .child(
                div()
                    .h_flex()
                    .justify_between()
                    .gap(px(6.))
                    .px(px(8.))
                    .child(div().text_sm().child("アバターの倍率"))
                    .child(
                        div()
                            .h_flex()
                            .gap(px(6.))
                            .child(step_button(
                                "pod-avatar-smaller",
                                "アバターを小さく",
                                Icon::Minus,
                                -10.,
                            ))
                            .child(div().text_xs().child(format!("{scale:.0}%")))
                            .child(step_button(
                                "pod-avatar-larger",
                                "アバターを大きく",
                                Icon::Plus,
                                10.,
                            )),
                    ),
            )
            .child(menu_link(
                "pod-avatar-center",
                "アバターの位置を戻す",
                Icon::Crosshair,
                theme,
                deferred(cx, |this, _, _| this.center_avatar()),
            )),
    )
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
