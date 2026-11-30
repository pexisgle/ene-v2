//! The capsule composer row: pill input, send orb, push-to-talk and menu orb.

use super::*;
use crate::ui::widgets::{CircleButtonStyle, circle_icon_button, floating_orb_button};
use gpui::{AnyElement, MouseDownEvent, MouseUpEvent};

/// Height of the capsule shell that holds the input and its orbs.
const CAPSULE_HEIGHT: f32 = 44.;
/// Diameter of the send and push-to-talk orbs inside the capsule.
const INNER_ORB: f32 = 30.;

/// The composer row below the bubble.
pub(super) fn render_capsule_dock(window: &Window, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    div()
        .w_full()
        .flex_shrink_0()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(capsule(window, &theme, cx))
        .child(menu_orb(window, &theme, cx))
        .into_any_element()
}

fn capsule(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .h(px(CAPSULE_HEIGHT))
        .rounded_full()
        .bg(theme.bg_surface)
        .border_2()
        .border_color(theme.border_float)
        .shadow(theme.float_shadow())
        .px(px(6.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .child(
            div().flex_1().min_w_0().pl(px(4.)).child(
                Input::new(&window.input)
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false),
            ),
        )
        .child(hold_orb(window, theme, cx))
        .when(voice::holding_ptt(window), |this| {
            this.child(circle_icon_button(
                "pod-ptt-cancel",
                CircleButtonStyle::new(Icon::Close, 22., 11.).tone(Tone::Danger),
                theme,
                {
                    let pod = cx.entity();
                    move |_, cx| {
                        pod.update(cx, voice::cancel_ptt);
                    }
                },
            ))
        })
        .when(
            window.conversation().running() || !window.playback.utterance.is_empty(),
            |this| {
                let pod = cx.entity();
                this.child(circle_icon_button(
                    "pod-stop-response",
                    CircleButtonStyle::new(Icon::Close, INNER_ORB, 14.).tone(Tone::Danger),
                    theme,
                    move |_, cx| {
                        pod.update(cx, |window, cx| {
                            window.playback.interrupt();
                            voice::stop_response(window);
                            cx.notify();
                        })
                    },
                ))
            },
        )
        .child(send_orb(window, theme, cx))
}

/// The borderless input pill, whose send orb brightens once there is text.
fn send_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> impl IntoElement {
    let can_send = chat::can_send(window)
        && (!window.input.read(cx).value().trim().is_empty()
            || !attachments::for_companion(window).is_empty());
    let pod = cx.entity();
    div()
        .id("pod-send")
        .flex_none()
        .size(px(INNER_ORB))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(if can_send {
            theme.accent
        } else {
            theme.bg_blush
        })
        .when(can_send, |this| {
            this.cursor_pointer()
                .hover(|this| this.bg(theme.accent_hover))
                .on_click(move |_, _, cx| {
                    pod.update(cx, chat::send_text);
                })
        })
        .child(icon(
            Icon::Send,
            14.,
            if can_send {
                theme.accent_fg
            } else {
                theme.ink_placeholder
            },
        ))
}

/// The hold-to-talk orb: pressed while the button is held down.
fn hold_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> impl IntoElement {
    let holding = voice::holding_ptt(window);
    let listening = !window.voice.interim_text.is_empty() || window.voice.gate_open;
    let (bg, fg) = if holding {
        (theme.accent, theme.accent_fg)
    } else if voice::auto_mic(window) || listening {
        (theme.mint_soft, theme.mint_fg)
    } else {
        (theme.bg_blush, theme.ink_muted)
    };
    let pod = cx.entity();
    div()
        .id("pod-hold-mic")
        .flex_none()
        .size(px(INNER_ORB))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(bg)
        .cursor_pointer()
        .child(icon(Icon::Mic, 14., fg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, _, cx| voice::holding(this, true, cx)),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _: &MouseUpEvent, _, cx| voice::holding(this, false, cx)),
        )
        .on_mouse_up_out(MouseButton::Left, move |_: &MouseUpEvent, _, cx| {
            pod.update(cx, |this, cx| voice::holding(this, false, cx));
        })
}

/// The detached orb that opens the controls popover.
fn menu_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let pod = cx.entity();
    let open = window.menu_open;
    floating_orb_button("pod-menu", Icon::More, open, theme, move |_, cx| {
        pod.update(cx, |this, cx| {
            this.menu_open = !open;
            cx.notify();
        });
    })
}
