//! The speech bubble that rides on the avatar's head.
//!
//! The pod stays docked where the user put it, because a text field that moves
//! while you type is hard to hit. Only what the companion says follows the
//! avatar: this passive window appears while a reply is being thought about,
//! streamed or spoken, lingers long enough to be read, then hides. It never
//! takes the keyboard, so the docked composer keeps focus throughout.
//!
//! Only Windows reports the head's screen position and lets a window place
//! itself there. Elsewhere the speech stays inside the pod as before.

use super::*;
use gpui::Task;
use std::time::Duration;

/// Width of the bubble window, including the room its shadow needs.
const WIDTH: f32 = 340.;
/// The transparent margin around the bubble that keeps its shadow visible.
const MARGIN: f32 = 8.;
/// Height of a bubble whose text fits on one line: the margin, the shell's
/// border and padding, one line, and the tail row below it.
const BASE_HEIGHT: f32 = 2. * MARGIN + 4. + 2. * 9. + LINE_HEIGHT + 3. + 10.;
/// Tallest the bubble grows; longer replies keep their newest lines in view.
const MAX_HEIGHT: f32 = 260.;
/// Height of one line of speech, as rendered.
const LINE_HEIGHT: f32 = 24.;
/// Width units per line, counting a full-width character as two. Kept
/// below the measured 36 so line-break rules never wrap one line more.
const LINE_UNITS: usize = 34;
/// Width of one unit of speech: half a full-width character.
const UNIT_WIDTH: f32 = 8.;
/// Everything around the text across: margin, border and padding.
const CHROME_WIDTH: f32 = 2. * MARGIN + 4. + 2. * 14. + 6.;
/// Narrowest bubble, so a one-word reply still reads as a bubble.
const MIN_WIDTH: f32 = 96.;
/// What the bubble says before the first word of a reply arrives.
const THINKING: &str = "考えています…";

/// What the bubble is saying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Speech {
    Thinking,
    /// One sentence of a spoken reply, shown as plain text while it is heard.
    Caption(String),
    Text {
        text: String,
        streaming: bool,
    },
}

impl Speech {
    /// The text the bubble shows for this speech.
    fn text(&self) -> &str {
        match self {
            Self::Thinking => THINKING,
            Self::Caption(text) | Self::Text { text, .. } => text,
        }
    }

    /// The window size this speech needs: as narrow as a short line allows,
    /// up to [`WIDTH`], and as tall as its wrapped lines, up to [`MAX_HEIGHT`].
    fn size(&self) -> gpui::Size<gpui::Pixels> {
        let widths: Vec<usize> = self
            .text()
            .lines()
            .map(|line| {
                line.chars()
                    .map(|ch| if ch.is_ascii() { 1 } else { 2 })
                    .sum::<usize>()
            })
            .collect();
        let widest = widths.iter().copied().max().unwrap_or(0).min(LINE_UNITS);
        let lines = widths
            .iter()
            .map(|units| units.max(&1).div_ceil(LINE_UNITS))
            .sum::<usize>()
            .max(1);
        // Text that wraps fills the widest bubble; a shorter line sets its own.
        let width = if widest >= LINE_UNITS {
            WIDTH
        } else {
            (CHROME_WIDTH + widest as f32 * UNIT_WIDTH).clamp(MIN_WIDTH, WIDTH)
        };
        let height = BASE_HEIGHT + (lines.saturating_sub(1) as f32) * LINE_HEIGHT;
        gpui::size(px(width), px(height.clamp(BASE_HEIGHT, MAX_HEIGHT)))
    }

    /// How long a finished reply stays up: long enough to read, then gone.
    fn linger(&self) -> Duration {
        if matches!(self, Self::Thinking) {
            return Duration::ZERO;
        }
        let millis = 4_000 + 70 * self.text().chars().count() as u64;
        Duration::from_millis(millis.clamp(6_000, 20_000))
    }
}

/// Whether the speech lives in its own window beside the avatar.
///
/// The bubble only appears once the avatar reports its head, so until then the
/// pod keeps the speech: hiding it in both places would show neither.
pub(super) fn detached(window: &Window) -> bool {
    window.bubble.is_some() && window.head.is_some()
}

/// What the companion is saying right now, if anything.
///
/// `None` also covers the states where the bubble must stay out of the way:
/// no host, first-run setup, and the expanded history that already shows the
/// reply.
fn live_speech(window: &Window) -> Option<Speech> {
    if !window.connected || layout::onboarding_companion(window).is_some() || window.expanded {
        return None;
    }
    let conversation = window.conversation();
    // A spoken reply shows the sentence being heard, so the bubble keeps up
    // with the voice instead of racing ahead with the streamed text.
    if let Some(caption) = heard(window) {
        return Some(Speech::Caption(caption));
    }
    if !conversation.partial().is_empty() {
        return Some(Speech::Text {
            text: conversation.partial().to_owned(),
            streaming: true,
        });
    }
    if chat::thinking(window) {
        return Some(Speech::Thinking);
    }
    if window.playback.speaking() {
        return latest_reply(window).map(|text| Speech::Text {
            text,
            streaming: false,
        });
    }
    None
}

/// The sentence this window's companion is being heard to say, if any.
///
/// A reply played for another companion on the same device belongs to that
/// companion's bubble, so an empty caption or another speaker shows nothing.
fn heard(window: &Window) -> Option<String> {
    if !window.playback.speaking() {
        return None;
    }
    let playing = window.playback.companion();
    if !playing.is_empty() && playing != window.companion {
        return None;
    }
    let caption = window.playback.caption();
    (!caption.is_empty()).then_some(caption)
}

/// What a speech settles into once nothing is live any more.
///
/// A finished stream becomes the stored message it streamed, and a turn that
/// never produced text leaves nothing behind. A caption stays as the last
/// sentence heard: the whole reply was never what the voice was saying.
fn settled(shown: Option<Speech>, reply: Option<String>) -> Option<Speech> {
    match shown? {
        Speech::Text { text, .. } => Some(Speech::Text {
            text: reply.unwrap_or(text),
            streaming: false,
        }),
        caption @ Speech::Caption(_) => Some(caption),
        Speech::Thinking => None,
    }
}

/// The newest companion line in the visible conversation.
fn latest_reply(window: &Window) -> Option<String> {
    window
        .conversation()
        .messages()
        .next_back()
        .filter(|message| message.role != w::message::Role::User)
        .map(|message| message.text.clone())
        .filter(|text| !text.trim().is_empty())
}

/// Opens the bubble window for `owner` when the avatar reports its head.
pub(crate) fn open(owner: &Entity<Window>, cx: &mut App) {
    if !cfg!(windows) || owner.read(cx).renderer.is_none() {
        return;
    }
    let source = owner.clone();
    let opened = gpui::open_window(
        gpui::WindowOptions {
            kind: gpui::WindowKind::PopUp,
            window_background: gpui::WindowBackgroundAppearance::Transparent,
            window_decorations: Some(gpui::WindowDecorations::Client),
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(WIDTH), px(BASE_HEIGHT)),
            ))),
            app_id: Some("ene-client".into()),
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            titlebar: None,
            focus: false,
            show: false,
            ..Default::default()
        },
        cx,
        move |window, cx| {
            window.set_window_title("ene-speech-bubble");
            #[cfg(windows)]
            if let Some(bubble) = ene_platform_os::window::PodWindow::for_window(window) {
                bubble.make_bubble();
            }
            cx.new(|cx| SpeechBubble::new(source, window, cx))
        },
    );
    match opened {
        Ok((_, view)) => owner.update(cx, |owner, cx| {
            owner.bubble = Some(view);
            cx.notify();
        }),
        Err(error) => tracing::warn!(%error, "the speech bubble could not be opened"),
    }
}

/// The bubble's native window.
///
/// A native move, resize or show calls the window procedure synchronously.
/// Made inside a GPUI update, GPUI cannot borrow its app state for those
/// messages and drops them, so its layout keeps the old viewport. Every native
/// change therefore runs from a spawned task, after the update has ended.
type NativeWindow = click_through::NativeWindow;

/// Moves the shown bubble beside the head and points its tail at it.
pub(super) fn follow(window: &mut Window, position: [i32; 2], cx: &mut Context<Window>) {
    if window.head == Some(position) {
        return;
    }
    window.head = Some(position);
    let Some((native, size)) = window
        .bubble
        .as_ref()
        .and_then(|view| view.read(cx).frame())
    else {
        return;
    };
    cx.spawn(async move |owner, cx| {
        if let Some(left) = native.anchor_near(position, size) {
            let _closed = owner.update(cx, |owner, cx| point_tail(owner, left, cx));
        }
    })
    .detach();
}

/// Puts the bubble's tail on the side that faces the head.
fn point_tail(owner: &mut Window, left: bool, cx: &mut Context<Window>) {
    if owner.tail_left != left {
        owner.tail_left = left;
        cx.notify();
    }
}

pub(super) struct SpeechBubble {
    owner: Entity<Window>,
    /// What is on screen; kept after the reply ends until the linger expires.
    shown: Option<Speech>,
    /// Whether the companion was speaking at the last sync.
    live: bool,
    /// The user closed this reply's bubble; the next reply shows again.
    dismissed: bool,
    linger: Option<Task<()>>,
    visible: bool,
    /// The window's size for what it shows, in physical pixels.
    size: [i32; 2],
    native: Option<NativeWindow>,
    /// The boxes the last frame painted, so the margin kept for the shadow
    /// around them lets clicks through.
    painted: click_through::Painted,
    _observe: Subscription,
}

impl SpeechBubble {
    fn new(owner: Entity<Window>, window: &mut GpuiWindow, cx: &mut Context<Self>) -> Self {
        // The bubble hides itself, and a hidden window is not redrawn, so the
        // visibility follows the owner here rather than in `render`.
        let observe = cx.observe_in(&owner, window, |this, _, window, cx| {
            this.sync(window, cx);
        });
        let painted = click_through::Painted::default();
        click_through::track(
            cx,
            window,
            painted.clone(),
            |bubble: &Self| bubble.visible,
            // Nothing of the bubble paints outside the shell and its tail.
            |_: &Self| false,
        );
        Self {
            owner,
            shown: None,
            live: false,
            dismissed: false,
            linger: None,
            visible: false,
            size: [0, 0],
            native: NativeWindow::for_window(window),
            painted,
            _observe: observe,
        }
    }

    /// Recomputes what the bubble shows and shows, hides or resizes the window.
    fn sync(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        let owner = self.owner.read(cx);
        let speech = live_speech(owner);
        let blocked =
            !owner.connected || owner.expanded || layout::onboarding_companion(owner).is_some();
        let reply = latest_reply(owner);
        let was_live = self.live;
        self.live = speech.is_some();
        if blocked {
            self.shown = None;
            self.linger = None;
            self.dismissed = false;
        } else if let Some(speech) = speech {
            if !was_live {
                self.dismissed = false;
            }
            self.linger = None;
            self.shown = (!self.dismissed).then_some(speech);
        } else if was_live {
            self.dismissed = false;
            self.shown = settled(self.shown.take(), reply);
            if let Some(shown) = &self.shown {
                let linger = shown.linger();
                self.linger = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(linger).await;
                    let _closed = this.update_in(cx, |this, window, cx| {
                        this.linger = None;
                        this.shown = None;
                        this.apply(window, cx);
                    });
                }));
            }
        }
        self.apply(window, cx);
    }

    /// Hides the bubble for the rest of this reply.
    fn dismiss(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        self.dismissed = self.live;
        self.shown = None;
        self.linger = None;
        self.apply(window, cx);
    }

    /// Shows, hides or resizes the native window for what the bubble shows.
    ///
    /// The bubble only appears next to a known head: placed nowhere, it would
    /// open at the platform's default frame.
    fn apply(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        let head = self.owner.read(cx).head;
        let visible = self.shown.is_some() && head.is_some();
        let size = self.shown.as_ref().map_or(self.size, |shown| {
            let size = shown.size();
            let scale = window.scale_factor();
            let physical = |length: gpui::Pixels| (f32::from(length) * scale).round() as i32;
            [physical(size.width), physical(size.height)]
        });
        let resized = size != self.size;
        self.size = size;
        let showing = visible && !self.visible;
        let hiding = !visible && self.visible;
        self.visible = visible;
        if let Some(native) = self.native
            && (showing || hiding || (visible && resized))
        {
            let owner = self.owner.clone();
            cx.spawn_in(window, async move |this, cx| {
                if hiding {
                    native.set_shown(false);
                    return;
                }
                // The frame carries the size, so the first show is already
                // right and a taller reply grows upward beside the head.
                let left = head.and_then(|head| native.anchor_near(head, size));
                if showing {
                    native.set_shown(true);
                }
                let _closed = this.update_in(cx, |_, window, cx| {
                    window.refresh();
                    cx.notify();
                });
                if let Some(left) = left {
                    owner.update(cx, |owner, cx| point_tail(owner, left, cx));
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// The native window and its size while the bubble is on screen.
    fn frame(&self) -> Option<(NativeWindow, [i32; 2])> {
        self.visible.then_some((self.native?, self.size))
    }
}

impl Render for SpeechBubble {
    fn render(&mut self, _: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let tail_left = self.owner.read(cx).tail_left;
        // This frame records the shell and tail; the shadow margin stays
        // click-through.
        self.painted.clear();
        let painted = self.painted.clone();
        let content: gpui::AnyElement = match &self.shown {
            None => div().into_any_element(),
            Some(Speech::Thinking) => div()
                .text_sm()
                .text_color(theme.ink_muted)
                .child(THINKING)
                .into_any_element(),
            Some(Speech::Text {
                text,
                streaming: true,
            })
            | Some(Speech::Caption(text)) => div().text_sm().child(text.clone()).into_any_element(),
            Some(Speech::Text { text, .. }) => chat::markdown("speech-bubble-text", text.clone()),
        };
        div()
            .id("speech-bubble")
            .size_full()
            .p(px(MARGIN))
            .font_family(resolve_ui_font_family(cx))
            .text_color(theme.ink)
            .v_flex()
            .justify_end()
            .gap(px(3.))
            .when(self.shown.is_some(), |root| {
                root.child(
                    div()
                        .id("speech-bubble-shell")
                        .w_full()
                        .flex_shrink_0()
                        .bg(theme.bg_surface)
                        .border_2()
                        .border_color(theme.border_float)
                        .shadow(theme.float_shadow())
                        .rounded(px(20.))
                        .when(tail_left, |shell| shell.rounded_bl(px(6.)))
                        .when(!tail_left, |shell| shell.rounded_br(px(6.)))
                        .px(px(14.))
                        .py(px(9.))
                        .cursor_pointer()
                        .tooltip(|_, cx| {
                            cx.new(|_| gpui::component::tooltip::Tooltip::new("クリックで閉じる"))
                                .into()
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx)))
                        .child(
                            div()
                                .id("speech-bubble-text-area")
                                // A reply taller than the bubble keeps its
                                // newest lines and clips the oldest at the
                                // top; the full text is in the history.
                                .max_h(px(MAX_HEIGHT - BASE_HEIGHT + LINE_HEIGHT))
                                .overflow_hidden()
                                .flex()
                                .flex_col_reverse()
                                .child(content),
                        )
                        .child(painted.cover()),
                )
                .child(tail(tail_left, &theme, &painted))
            })
    }
}

/// The small dot under the bubble, on the side that faces the head.
fn tail(left: bool, theme: &Theme, painted: &click_through::Painted) -> gpui::Div {
    div()
        .w_full()
        .flex_shrink_0()
        .h_flex()
        .when(left, |row| row.justify_start().pl(px(6.)))
        .when(!left, |row| row.justify_end().pr(px(6.)))
        .child(
            div()
                .size(px(10.))
                .rounded_full()
                .bg(theme.bg_surface)
                .border_2()
                .border_color(theme.border_float),
        )
        .child(painted.cover())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_replies_grow_the_bubble_up_to_its_cap() {
        let short = Speech::Text {
            text: "うん".into(),
            streaming: false,
        };
        let long = Speech::Text {
            text: "あ".repeat(400),
            streaming: false,
        };
        assert_eq!(short.size().height, px(BASE_HEIGHT));
        assert_eq!(long.size().height, px(MAX_HEIGHT));
        assert_eq!(Speech::Thinking.size().height, px(BASE_HEIGHT));
    }

    /// A short line must not stretch the bubble to its full width.
    #[test]
    fn a_short_line_keeps_the_bubble_narrow() {
        let short = Speech::Text {
            text: "うん".into(),
            streaming: false,
        };
        let long = Speech::Text {
            text: "あ".repeat(400),
            streaming: false,
        };
        assert_eq!(short.size().width, px(MIN_WIDTH));
        assert!(Speech::Thinking.size().width < px(WIDTH / 2.));
        assert_eq!(long.size().width, px(WIDTH));
    }

    #[test]
    fn a_longer_reply_stays_up_longer_within_bounds() {
        let text = |count: usize| Speech::Text {
            text: "あ".repeat(count),
            streaming: false,
        };
        assert_eq!(text(1).linger(), Duration::from_secs(6));
        assert!(text(120).linger() > text(40).linger());
        assert_eq!(text(10_000).linger(), Duration::from_secs(20));
        assert_eq!(Speech::Thinking.linger(), Duration::ZERO);
    }

    /// A spoken sentence is one line of plain text, sized like the same text
    /// streamed rather than like a paragraph of markdown.
    #[test]
    fn a_caption_is_sized_and_lingered_as_plain_text() {
        let sentence = "今日はいい天気ですね。";
        let caption = Speech::Caption(sentence.into());
        let plain = Speech::Text {
            text: sentence.into(),
            streaming: false,
        };
        assert_eq!(caption.size(), plain.size());
        assert_eq!(caption.linger(), plain.linger());
        assert_eq!(caption.text(), sentence);
    }

    /// The whole reply must never replace a sentence that was being heard.
    #[test]
    fn a_settled_caption_stays_the_last_sentence_heard() {
        let heard = Speech::Caption("最後の文です。".into());
        assert_eq!(
            settled(
                Some(heard.clone()),
                Some("最後の文です。続きの文です。".into())
            ),
            Some(heard)
        );
    }

    #[test]
    fn a_settled_stream_and_a_thought_settle_as_before() {
        let streamed = Speech::Text {
            text: "途中".into(),
            streaming: true,
        };
        assert_eq!(
            settled(Some(streamed), Some("全文".into())),
            Some(Speech::Text {
                text: "全文".into(),
                streaming: false,
            })
        );
        assert_eq!(settled(Some(Speech::Thinking), Some("全文".into())), None);
        assert_eq!(settled(None, Some("全文".into())), None);
    }
}
