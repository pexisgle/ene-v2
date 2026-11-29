//! Conversation surface of the pod: sending, markdown history, waiting states.

use super::*;
use crate::ui::{
    icons::{Icon, icon},
    widgets::{ButtonStyle, pill_button, status_pill},
};

/// The line the empty pod offers as a first turn.
const GREETING: &str = "こんにちは";

/// The speech line the mini bubble shows, preferring the live stream.
pub(super) fn latest_speech(window: &Window) -> String {
    if !window.partial.is_empty() {
        return window.partial.clone();
    }
    window
        .history
        .get(&window.companion)
        .into_iter()
        .flat_map(|timeline| timeline.messages.values())
        .rev()
        .find(|message| message.role != w::message::Role::Trigger)
        .map_or_else(String::new, |message| message.text.clone())
}

/// True while a turn is pending and no text delta has arrived yet.
pub(super) fn thinking(window: &Window) -> bool {
    window.working.is_some() && window.partial.is_empty()
}

pub(super) fn history_empty(window: &Window) -> bool {
    window
        .history
        .get(&window.companion)
        .is_none_or(|timeline| timeline.messages.is_empty())
}

pub(super) fn can_send(window: &Window) -> bool {
    !window.companion.is_empty()
        && window.connected
        && !window.draft.as_ref().is_some_and(|draft| draft.sending)
}

pub(super) fn send_text(window: &mut Window, cx: &mut Context<Window>) {
    let text = window.input.read(cx).value().trim().to_owned();
    send_with(window, &text, cx);
}

pub(super) fn send_greeting(window: &mut Window, cx: &mut Context<Window>) {
    send_with(window, GREETING, cx);
}

fn send_with(window: &mut Window, text: &str, cx: &mut Context<Window>) {
    let files = attachments::for_companion(window);
    if !can_send(window) || (text.is_empty() && files.is_empty()) {
        return;
    }
    let request = window
        .draft
        .as_ref()
        .filter(|draft| {
            draft.input == text
                && draft.files == files
                && draft.request.companion_id == window.companion
        })
        .map_or_else(
            || w::SendRequest {
                mutation: mutation(0),
                companion_id: window.companion.clone(),
                text: attachments::merge(text, files),
                ..Default::default()
            },
            |draft| draft.request.clone(),
        );
    let files = files.to_vec();
    if window.submit(Action::Send(request.clone())) {
        window.draft = Some(Draft {
            input: text.to_owned(),
            files,
            request,
            sending: true,
        });
        window.menu_open = false;
        window.notice.clear();
    }
    cx.notify();
}

pub(super) fn retry_draft(window: &mut Window, cx: &mut Context<Window>) {
    let Some(request) = window
        .draft
        .as_ref()
        .filter(|draft| !draft.sending)
        .map(|draft| draft.request.clone())
    else {
        return;
    };
    if !window.connected {
        return;
    }
    if window.submit(Action::Send(request)) {
        if let Some(draft) = &mut window.draft {
            draft.sending = true;
        }
        window.notice.clear();
    }
    cx.notify();
}

pub(super) fn dismiss_draft(window: &mut Window, cx: &mut Context<Window>) {
    window.draft = None;
    cx.notify();
}

/// The bubble body for the conversation states.
pub(super) fn bubble_body(
    window: &Window,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    if window.expanded {
        expanded_body(window, theme, cx)
    } else {
        mini_body(window, theme, cx)
    }
}

fn mini_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    let is_thinking = thinking(window);
    let speech = latest_speech(window);
    let streamed = !window.partial.is_empty();
    let speech_row: gpui::AnyElement = if is_thinking {
        thinking_row(theme)
    } else if speech.is_empty() {
        div()
            .text_xs()
            .text_color(theme.ink_placeholder)
            .child("話しかけてみましょう。")
            .into_any_element()
    } else if streamed {
        div()
            .text_sm()
            .text_color(theme.ink)
            .child(speech)
            .into_any_element()
    } else {
        markdown("pod-mini-markdown", speech)
    };
    let work = layout::running_work(window);
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .id("pod-mini-speech")
                .max_h(px(196.))
                .overflow_y_scroll()
                .text_sm()
                .text_color(theme.ink)
                .child(speech_row),
        )
        .when(
            history_empty(window) && !is_thinking && can_send(window),
            |this| this.child(greeting_cta(theme, cx)),
        )
        .when(!window.voice.interim_text.is_empty(), |this| {
            this.child(live_stt_pill(&window.voice.interim_text, theme))
        })
        .when_some(work, |this, id| {
            this.child(controls::stop_banner(id, theme, cx))
        })
        .into_any_element()
}

fn expanded_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    let work = layout::running_work(window);
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .flex_1()
        .min_h_0()
        .child(transcript(window, theme, cx))
        .when(!window.voice.interim_text.is_empty(), |this| {
            this.child(live_stt_pill(&window.voice.interim_text, theme))
        })
        .when_some(work, |this, id| {
            this.child(controls::stop_banner(id, theme, cx))
        })
        .into_any_element()
}

fn transcript(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    let Some(timeline) = window.history.get(&window.companion) else {
        return empty_transcript(window, theme);
    };
    let rows = timeline
        .messages
        .values()
        .rev()
        .filter(|message| message.role != w::message::Role::Trigger)
        .map(|message| message_row(message, theme));
    div()
        .id("history")
        .flex()
        .flex_col_reverse()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .gap(px(8.))
        .when(thinking(window), |this| this.child(thinking_row(theme)))
        .when(!window.partial.is_empty(), |this| {
            this.child(bubble(
                false,
                markdown("pod-partial-stream", window.partial.clone()),
                theme,
            ))
        })
        .children(rows)
        .children(older_history(timeline.next_before, cx))
        .into_any_element()
}

fn empty_transcript(window: &Window, theme: &Theme) -> gpui::AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .when(thinking(window), |this| this.child(thinking_row(theme)))
        .when(!thinking(window), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_placeholder)
                    .child("会話履歴はまだありません"),
            )
        })
        .into_any_element()
}

fn older_history(before: Option<u64>, cx: &Context<Window>) -> Option<gpui::AnyElement> {
    let before = before.filter(|before| *before != 0)?;
    let pod = cx.entity();
    Some(pill_button(
        "older-history",
        "以前の会話を表示",
        ButtonStyle::new(Tone::Ghost),
        &Theme::strawberry_milk(),
        move |_, cx| {
            pod.update(cx, |this, _| {
                if !this.companion.is_empty() {
                    let companion = this.companion.clone();
                    this.submit(Action::History(companion, before));
                }
            });
        },
    ))
}

fn message_row(message: &w::Message, theme: &Theme) -> gpui::AnyElement {
    let own = message.role == w::message::Role::User;
    let body = if own {
        div()
            .text_sm()
            .child(message.text.clone())
            .into_any_element()
    } else {
        markdown(message.id.clone(), message.text.clone())
    };
    bubble(own, body, theme)
}

/// One chat bubble, with a `4px` corner pointing at its speaker.
fn bubble(own: bool, body: gpui::AnyElement, theme: &Theme) -> gpui::AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .when(own, gpui::Styled::items_end)
        .when(!own, gpui::Styled::items_start)
        .child(
            div()
                .max_w(px(320.))
                .px(px(12.))
                .py(px(8.))
                .rounded(crate::ui::theme::radius::surface())
                .when(own, |this| {
                    this.rounded_br(px(4.))
                        .bg(theme.bg_user_msg)
                        .text_color(theme.ink)
                })
                .when(!own, |this| {
                    this.rounded_bl(px(4.))
                        .bg(theme.bg_blush)
                        .text_color(theme.ink)
                })
                .child(body),
        )
        .into_any_element()
}

/// Renders assistant markdown with clickable links and no remote images.
pub(super) fn markdown(id: impl Into<gpui::ElementId>, text: String) -> gpui::AnyElement {
    gpui::component::text::TextView::markdown(id, text)
        .selectable(true)
        .image_source(|_| gpui::ImageSource::Custom(std::sync::Arc::new(|_, _| None)))
        .on_link_click(|url, _, _, cx| {
            if url.starts_with("https://") || url.starts_with("http://") {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

fn thinking_row(theme: &Theme) -> gpui::AnyElement {
    status_pill(
        "返答を考えています…",
        Some(theme.amber),
        theme.bg_blush,
        theme.ink_muted,
    )
}

fn live_stt_pill(text: &str, theme: &Theme) -> gpui::AnyElement {
    div()
        .rounded_full()
        .bg(theme.mint_soft)
        .px(px(10.))
        .py(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(icon(Icon::Mic, 12., theme.mint_fg))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.mint_fg)
                .truncate()
                .child(format!("「{text}」")),
        )
        .into_any_element()
}

fn greeting_cta(theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    let pod = cx.entity();
    pill_button(
        "pod-greet",
        format!("「{GREETING}」を送る"),
        ButtonStyle::new(Tone::Primary).icon(Icon::Send),
        theme,
        move |_, cx| {
            pod.update(cx, send_greeting);
        },
    )
}
