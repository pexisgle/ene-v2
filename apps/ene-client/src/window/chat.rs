//! Conversation surface of the pod: sending, markdown history, waiting states
//! and the text files the composer carries into the next turn.

use super::*;
use crate::ui::{
    icons::Icon,
    widgets::{ButtonStyle, deferred, pill_button, status_pill},
};
use std::io::Read as _;

/// The line the empty pod offers as a first turn.
const GREETING: &str = "こんにちは";

/// How many files one companion may hold at once.
const MAX_FILES: usize = 3;
/// Largest attachment text accepted, in bytes.
const MAX_FILE_BYTES: u64 = 3 * 1024;

/// The speech line the mini bubble shows, preferring the live stream.
pub(super) fn latest_speech(window: &Window) -> String {
    let conversation = window.conversation();
    if !conversation.partial().is_empty() {
        return conversation.partial().to_owned();
    }
    conversation
        .messages()
        .next_back()
        .map_or_else(String::new, |message| message.text.clone())
}

/// True while a turn is pending and no text delta has arrived yet.
pub(super) fn thinking(window: &Window) -> bool {
    let conversation = window.conversation();
    conversation.running() && conversation.partial().is_empty()
}

pub(super) fn history_empty(window: &Window) -> bool {
    !window.conversation().has_history()
}

pub(super) fn can_send(window: &Window) -> bool {
    !window.companion.is_empty()
        && window.connected
        && layout::onboarding_companion(window).is_none()
        && !window.draft.as_ref().is_some_and(|draft| draft.sending)
}

pub(super) fn send_text(window: &mut Window, gpui: &mut GpuiWindow, cx: &mut Context<Window>) {
    let text = value(&window.input, cx);
    send_with(window, &text, gpui, cx);
}

pub(super) fn send_greeting(window: &mut Window, gpui: &mut GpuiWindow, cx: &mut Context<Window>) {
    send_with(window, GREETING, gpui, cx);
}

fn send_with(window: &mut Window, text: &str, gpui: &mut GpuiWindow, cx: &mut Context<Window>) {
    let files = for_companion(window);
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
                companion_id: window.companion.clone(),
                text: merge(text, files),
                message_id: crate::network::id(),
                ..Default::default()
            },
            |draft| draft.request.clone(),
        );
    let files = files.to_vec();
    if window.submit(Action::Send(request.clone())) {
        // The host cancels the running reply; the voice already played here stops too.
        window.playback.interrupt();
        window.draft = Some(Draft {
            input: text.to_owned(),
            files,
            request,
            sending: true,
        });
        window.menu_open = false;
        window.notice.clear();
        // The field is emptied now, while the person is submitting, and never
        // when the host answers: by then it may hold the next message.
        window.clear_sent_text(text, gpui, cx);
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

/// Whether a message's text may go back into the composer, after a send that
/// never reached the host or a turn the host took back.
///
/// Only an untouched field is written. Typing that started while the send was
/// in flight, and a Japanese IME composition being converted, belong to the
/// next message and would be lost with it.
pub(super) fn restorable(composer: &str, composing: bool) -> bool {
    composer.trim().is_empty() && !composing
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
    let streamed = !window.conversation().partial().is_empty();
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
    div()
        .v_flex()
        .gap(px(8.))
        // The head bubble says this when it exists; the dock only adds what
        // needs a click.
        .when(!bubble::detached(window), |this| {
            this.child(
                div()
                    .id("pod-mini-speech")
                    .max_h(px(196.))
                    .overflow_y_scroll()
                    .text_sm()
                    .text_color(theme.ink)
                    .child(speech_row),
            )
        })
        .when(offers_greeting(window), |this| {
            this.child(greeting_cta(theme, cx))
        })
        .into_any_element()
}

fn expanded_body(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    div()
        .v_flex()
        .gap(px(8.))
        .flex_1()
        .min_h_0()
        .child(transcript(window, theme, cx))
        .into_any_element()
}

fn transcript(window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    let conversation = window.conversation();
    let partial = conversation.partial();
    if !conversation.has_history() && conversation.older_before().is_none() && partial.is_empty() {
        return empty_transcript(window, theme);
    }
    let rows = conversation
        .messages()
        .rev()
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
        .when(!partial.is_empty(), |this| {
            this.child(bubble(
                false,
                markdown("pod-partial-stream", partial.to_owned()),
                theme,
            ))
        })
        .children(rows)
        .children(older_history(conversation.older_before(), cx))
        .into_any_element()
}

fn empty_transcript(window: &Window, theme: &Theme) -> gpui::AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .v_flex()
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
    let before = before?;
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
        .v_flex()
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

/// Whether the empty conversation offers a one-press first line.
pub(super) fn offers_greeting(window: &Window) -> bool {
    history_empty(window) && !thinking(window) && can_send(window)
}

fn greeting_cta(theme: &Theme, cx: &Context<Window>) -> gpui::AnyElement {
    pill_button(
        "pod-greet",
        format!("「{GREETING}」を送る"),
        ButtonStyle::new(Tone::Primary).icon(Icon::Send),
        theme,
        deferred(cx, send_greeting),
    )
}

/// One user-selected text file, held locally until the composer is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attachment {
    name: String,
    text: String,
}

/// Reads the picked files off the UI thread and files them under `character`.
pub(super) fn add_attachment(
    window: &mut Window,
    character: String,
    paths: Vec<PathBuf>,
    cx: &mut Context<Window>,
) {
    if window.companion != character {
        window.select_companion(character.clone(), cx);
    }
    let task = cx.background_spawn(async move {
        let mut rejected = paths.len() > MAX_FILES;
        let mut files = Vec::new();
        for path in paths.iter().take(MAX_FILES) {
            match read(path) {
                Ok(file) => files.push(file),
                Err(_) => rejected = true,
            }
        }
        (files, rejected)
    });
    cx.spawn(async move |this, cx| {
        let (files, rejected) = task.await;
        let _closed = this.update(cx, |window, cx| {
            let stored = window.attachments.entry(character).or_default();
            let mut rejected = rejected;
            for file in files {
                if !stored.contains(&file) && stored.len() < MAX_FILES {
                    stored.push(file);
                } else if stored.len() == MAX_FILES {
                    rejected = true;
                }
            }
            if rejected {
                window.notice =
                    "添付できるのは UTF-8 のテキストファイル 3 件までです（1 件 3 KB 以下）。"
                        .into();
            }
            cx.notify();
        });
    })
    .detach();
}

/// Reads one attachment, refusing anything that is not a small text file.
///
/// The size comes from the opened handle, so the check and the read see the
/// same file instead of two paths that a swap could separate.
fn read(path: &std::path::Path) -> anyhow::Result<Attachment> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= MAX_FILE_BYTES,
        "unsupported attachment"
    );
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
    anyhow::ensure!(
        text.len() as u64 <= MAX_FILE_BYTES && !text.contains('\0'),
        "unsupported attachment"
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect();
    Ok(Attachment { name, text })
}

/// The files waiting to be sent to the visible companion.
pub(super) fn for_companion(window: &Window) -> &[Attachment] {
    window
        .attachments
        .get(&window.companion)
        .map_or(&[], Vec::as_slice)
}

/// Appends every attachment behind a fence the file cannot close itself.
pub(super) fn merge(message: &str, files: &[Attachment]) -> String {
    use std::fmt::Write as _;

    let mut text = message.to_owned();
    for file in files {
        let fence = "`".repeat(
            file.text
                .split(|ch| ch != '`')
                .map(str::len)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(3),
        );
        let _written = write!(
            text,
            "\n\n添付ファイル《{}》\n{fence}\n{}\n{fence}",
            file.name, file.text
        );
    }
    text
}

/// The removable chips for the pending attachments, if there are any.
pub(super) fn chips(window: &Window, theme: &Theme, cx: &Context<Window>) -> Option<gpui::Div> {
    let files = for_companion(window);
    if files.is_empty() {
        return None;
    }
    let disabled = window.draft.as_ref().is_some_and(|draft| draft.sending);
    Some(
        div()
            .flex()
            .gap(px(5.))
            .children(files.iter().enumerate().map(|(index, file)| {
                let file = file.clone();
                let pod = cx.entity();
                let id = window.companion.clone();
                let name = file.name.clone();
                div()
                    .id(gpui::SharedString::from(format!("attachment-{index}")))
                    .max_w(px(128.))
                    .truncate()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(theme.bg_surface)
                    .text_color(theme.ink)
                    .text_xs()
                    .when(!disabled, |chip| {
                        chip.cursor_pointer().on_click(move |_, _, cx| {
                            pod.update(cx, |window, cx| {
                                if let Some(files) = window.attachments.get_mut(&id) {
                                    files.retain(|item| item != &file);
                                }
                                cx.notify();
                            });
                        })
                    })
                    .child(format!("{name} ×"))
            }))
            .child(window.painted.cover()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attachment_cannot_close_its_own_code_fence() {
        let merged = merge(
            "確認して",
            &[Attachment {
                name: "a.md".into(),
                text: "```\n内容\n```".into(),
            }],
        );
        assert_eq!(
            merged,
            "確認して\n\n添付ファイル《a.md》\n````\n```\n内容\n```\n````"
        );
    }

    /// A failed send puts its text back only while the composer is untouched.
    #[test]
    fn a_failed_send_never_overwrites_typing() {
        assert!(restorable("", false));
        // A half-converted first character is typing too.
        assert!(!restorable("", true));
        assert!(!restorable("つぎの", false));
        assert!(!restorable("つぎの", true));
        // Whitespace alone is not a message.
        assert!(restorable("  ", false));
    }
}
