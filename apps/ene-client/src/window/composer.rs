//! The dock row under the pod: the text capsule or, while the microphone
//! listens on its own, the voice bar that replaces it, plus the menu orb.

use super::*;
use crate::ui::widgets::{CircleButtonStyle, circle_icon_button, deferred, menu_orb};
use gpui::component::input::Input;
use gpui::{AnyElement, MouseButton, MouseDownEvent, MouseUpEvent};

/// Height of the capsule shell that holds the input and its orbs.
pub(super) const CAPSULE_HEIGHT: f32 = 44.;
/// Diameter of the send and push-to-talk orbs inside the capsule.
const INNER_ORB: f32 = 30.;

/// The composer row below the bubble.
pub(super) fn render_capsule_dock(
    window: &Window,
    onboarding: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let theme = Theme::strawberry_milk();
    div()
        .w_full()
        .flex_shrink_0()
        .relative()
        .h_flex()
        .gap(px(8.))
        .justify_end()
        .when(!onboarding && window.connected, |dock| {
            if voice::auto_mic(window) {
                dock.child(voice_bar(window, &theme, cx))
            } else {
                dock.child(capsule(window, &theme, cx))
            }
        })
        .child(menu::popover(
            window,
            &theme,
            cx,
            menu_orb(window.menu_open, &theme),
        ))
        .into_any_element()
}

/// The capsule shell shared by the text composer and the voice bar.
fn shell(theme: &Theme) -> gpui::Div {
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
        .h_flex()
        .gap(px(4.))
}

fn capsule(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let holding = voice::holding_ptt(window);
    shell(theme)
        .child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .pl(px(4.))
                .child(
                    Input::new(&window.input)
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false),
                )
                // While the pad is held the field shows what is being heard,
                // in place of the text, so the capsule never grows a row.
                .when(holding, |field| {
                    field.child(
                        div()
                            .absolute()
                            .inset_0()
                            .pl(px(4.))
                            .bg(theme.bg_surface)
                            .h_flex()
                            .child(transcript(window, theme)),
                    )
                }),
        )
        .child(hold_orb(window, theme, cx))
        .when(holding, |this| {
            this.child(circle_icon_button(
                "pod-ptt-cancel",
                CircleButtonStyle::new(Icon::Close, "音声入力を取り消す", 22., 11.)
                    .tone(Tone::Danger),
                theme,
                {
                    let pod = cx.entity();
                    move |_, cx| {
                        pod.update(cx, voice::cancel_ptt);
                    }
                },
            ))
        })
        .children(stop_orb(window, theme, cx))
        .child(send_orb(window, theme, cx))
}

/// The hands-free bar: no text field, just what the microphone hears.
///
/// The keyboard orb leaves voice mode and puts the caret in the text field,
/// so switching back to typing is one press instead of a trip to the menu.
fn voice_bar(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    let muted = window.voice.muted;
    shell(theme)
        .child(circle_icon_button(
            "pod-voice-mute",
            CircleButtonStyle::new(
                if muted { Icon::MicOff } else { Icon::Mic },
                if muted {
                    "ミュートを解除"
                } else {
                    "マイクをミュート"
                },
                INNER_ORB,
                14.,
            )
            .tone(if muted { Tone::Ghost } else { Tone::Mint }),
            theme,
            deferred(cx, |this, _, cx| this.toggle_microphone_mute(cx)),
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(4.))
                .h_flex()
                .child(transcript(window, theme)),
        )
        .children(stop_orb(window, theme, cx))
        .child(circle_icon_button(
            "pod-voice-keyboard",
            CircleButtonStyle::new(Icon::Keyboard, "文字で入力", INNER_ORB, 14.),
            theme,
            deferred(cx, |this, window, cx| {
                voice::toggle_auto_mic(this, cx);
                this.input.update(cx, |input, cx| input.focus(window, cx));
            }),
        ))
}

/// One line saying what the microphone hears right now.
fn transcript(window: &Window, theme: &Theme) -> gpui::Div {
    let interim = &window.voice.interim_text;
    let (text, color) = if window.voice.muted && voice::auto_mic(window) {
        ("マイクはミュート中です".to_owned(), theme.ink_placeholder)
    } else if !interim.is_empty() {
        (format!("「{interim}」"), theme.mint_fg)
    } else if window.voice.gate_open || voice::holding_ptt(window) {
        ("聞き取っています…".to_owned(), theme.mint_fg)
    } else {
        ("話しかけてください".to_owned(), theme.ink_placeholder)
    };
    div()
        .flex_1()
        .min_w_0()
        .text_sm()
        .text_color(color)
        .truncate()
        .child(text)
}

/// Interrupts a reply that is still being written or read aloud.
fn stop_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> Option<AnyElement> {
    if !window.conversation().running() && window.playback.utterance.is_empty() {
        return None;
    }
    let pod = cx.entity();
    Some(circle_icon_button(
        "pod-stop-response",
        CircleButtonStyle::new(Icon::Close, "応答を停止", INNER_ORB, 14.).tone(Tone::Danger),
        theme,
        move |_, cx| {
            pod.update(cx, |window, cx| {
                window.playback.interrupt();
                voice::stop_response(window);
                cx.notify();
            })
        },
    ))
}

/// The borderless input pill, whose send orb brightens once there is text.
fn send_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> impl IntoElement {
    let can_send = chat::can_send(window)
        && (!window.input.read(cx).value().trim().is_empty()
            || !chat::for_companion(window).is_empty());
    let pod = cx.entity();
    circle_icon_button(
        "pod-send",
        CircleButtonStyle::new(Icon::Send, "メッセージを送信", INNER_ORB, 14.)
            .tone(Tone::Primary)
            .enabled(can_send),
        theme,
        move |_, cx| pod.update(cx, chat::send_text),
    )
}

/// The hold-to-talk orb: pressed while the button is held down.
fn hold_orb(window: &Window, theme: &Theme, cx: &Context<Window>) -> impl IntoElement {
    const HINT: &str = "押している間だけ話す（Ctrl+M で常に聞き取る）";
    let holding = voice::holding_ptt(window);
    let (bg, fg) = if holding {
        (theme.accent, theme.accent_fg)
    } else {
        (theme.bg_blush, theme.ink_muted)
    };
    let pod = cx.entity();
    div()
        .id("pod-hold-mic")
        .aria_label(HINT)
        .tooltip(|_, cx| {
            cx.new(|_| gpui::component::tooltip::Tooltip::new(HINT))
                .into()
        })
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
