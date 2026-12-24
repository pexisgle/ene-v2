//! The bubble a companion speaks in, beside the head of its avatar.
//!
//! The pod stays where the person put it, as a field that moves is hard to type
//! into. Only the words follow the avatar. Windows alone says where a head is
//! and lets a window stand there; elsewhere the pod shows the words itself.

use super::{Pod, Speech, history};
use crate::{desktop::Desk, floating};
use anyhow::Result;
use ene_platform_os::window::{OwnWindow, Side};
use gpui::{
    AnyWindowHandle, App, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Task, Window,
    base::StyledExt as _, component::ActiveTheme as _, div, prelude::FluentBuilder as _, px, size,
};
use std::time::Duration;

const SIZE: gpui::Size<gpui::Pixels> = size(px(340.), px(260.));

pub(super) struct SpeechBubble {
    pod: Entity<Pod>,
    /// Whose words are shown.
    companion: String,
    showing: Showing,
    window: Option<OwnWindow>,
    /// Where the head was when the bubble was put beside it.
    head: Option<[i32; 2]>,
    /// On which side of the bubble the head is.
    side: Side,
}

#[derive(Debug, Default)]
enum Showing {
    #[default]
    Nothing,
    /// What is being said.
    Live(Speech),
    /// The end of what was said, until there was time to read it.
    Lingering { text: String, _read: Task<()> },
    /// Closed by the person for as long as this reply lasts.
    Dismissed,
}

/// How long the last words stay: as long as it takes to read them.
fn reading(text: &str) -> Duration {
    let millis = 4_000 + 70 * text.chars().count() as u64;
    Duration::from_millis(millis.clamp(6_000, 20_000))
}

pub(super) fn open(
    pod: &Entity<Pod>,
    cx: &mut App,
) -> Task<Result<(AnyWindowHandle, Entity<SpeechBubble>)>> {
    let bounds = gpui::Bounds::new(gpui::Point::default(), SIZE);
    let pod = pod.clone();
    floating::open("ene-speech-bubble", bounds, false, cx, |window, cx| {
        SpeechBubble::new(pod, window, cx)
    })
}

impl SpeechBubble {
    fn new(pod: Entity<Pod>, window: &Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&pod, |bubble, _, cx| bubble.follow(cx)).detach();
        let mut heads = Desk::of(cx).overlay.heads();
        cx.spawn(async move |bubble, cx| {
            while heads.changed().await.is_ok() {
                if bubble.update(cx, Self::follow).is_err() {
                    return;
                }
            }
        })
        .detach();
        let window = OwnWindow::of(window);
        cx.spawn(async move |_, _| window.map(OwnWindow::stay_passive))
            .detach();
        Self {
            pod,
            companion: String::new(),
            showing: Showing::Nothing,
            window,
            head: None,
            side: Side::Left,
        }
    }

    /// Shows what the companion of the pod says, where its head is.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let pod = self.pod.read(cx);
        let elsewhere = pod.history || !pod.speaks_beside_avatar(cx);
        let speech = pod.speech(cx);
        if elsewhere || self.companion != pod.companion {
            pod.companion.clone_into(&mut self.companion);
            self.showing = Showing::Nothing;
        }
        if !elsewhere {
            self.hear(speech, cx);
        }
        if matches!(self.showing, Showing::Live(_) | Showing::Lingering { .. }) {
            self.stand(cx);
        }
        cx.notify();
    }

    fn hear(&mut self, speech: Option<Speech>, cx: &Context<Self>) {
        self.showing = match (std::mem::take(&mut self.showing), speech) {
            (Showing::Dismissed, Some(_)) => Showing::Dismissed,
            (_, Some(speech)) => Showing::Live(speech),
            (Showing::Live(Speech::Said(text)), None) => {
                let time = reading(&text);
                let _read = cx.spawn(async move |bubble, cx| {
                    cx.background_executor().timer(time).await;
                    let _closed = bubble.update(cx, |bubble, cx| {
                        bubble.showing = Showing::Nothing;
                        cx.notify();
                    });
                });
                Showing::Lingering { text, _read }
            }
            (lingering @ Showing::Lingering { .. }, None) => lingering,
            (_, None) => Showing::Nothing,
        };
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.showing = match self.showing {
            Showing::Live(_) => Showing::Dismissed,
            _ => Showing::Nothing,
        };
        cx.notify();
    }

    /// What is there to be read.
    fn words(&self) -> Option<Speech> {
        match &self.showing {
            Showing::Nothing | Showing::Dismissed => None,
            Showing::Live(speech) => Some(speech.clone()),
            Showing::Lingering { text, .. } => Some(Speech::Said(text.clone())),
        }
    }

    /// Puts the bubble beside the head, once it is no longer there.
    fn stand(&mut self, cx: &Context<Self>) {
        let heads = Desk::of(cx).overlay.heads();
        let head = heads.borrow().get(&self.companion).copied();
        let moved = std::mem::replace(&mut self.head, head) != head;
        let (Some(window), Some([x, y]), true) = (self.window, head, moved) else {
            return;
        };
        cx.spawn(async move |bubble, cx| {
            let Some(side) = window.stand_beside((x, y)) else {
                return;
            };
            let _closed = bubble.update(cx, |bubble, cx| {
                if std::mem::replace(&mut bubble.side, side) != side {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for SpeechBubble {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let words = self.words().map(|speech| {
            // The end of a long reply stays in view; the pod has all of it.
            let words = div()
                .max_h_full()
                .overflow_hidden()
                .flex()
                .flex_col_reverse()
                .child(history::speech("speech", speech));
            div()
                .id("words")
                .max_w_full()
                .max_h_full()
                .px_4()
                .py_2()
                .rounded_2xl()
                .map(|words| match self.side {
                    Side::Left => words.rounded_bl_sm(),
                    Side::Right => words.rounded_br_sm(),
                })
                .border_2()
                .border_color(cx.theme().border)
                .bg(cx.theme().background)
                .shadow_md()
                .text_sm()
                .text_color(cx.theme().foreground)
                .cursor_pointer()
                .on_click(cx.listener(|bubble, _, _, cx| bubble.dismiss(cx)))
                .child(words)
        });
        div()
            .size_full()
            .p(px(14.))
            .v_flex()
            .justify_end()
            .map(|corner| match self.side {
                Side::Left => corner.items_start(),
                Side::Right => corner.items_end(),
            })
            .child(
                div()
                    .relative()
                    .max_w_full()
                    .max_h_full()
                    .v_flex()
                    .children(words)
                    .child(floating::here()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{super::testing::Bench, *};
    use crate::overlay::testing::drawing;
    use ene_rpc as w;
    use gpui::TestAppContext;

    /// The words of a reply stay until they can have been read, unless the
    /// person closes them: then the rest of that reply is not shown either.
    #[gpui::test]
    fn a_reply_is_there_until_it_is_read_or_closed(cx: &mut TestAppContext) {
        let mut bench = Bench::new(drawing("ene"), cx);
        let pod = bench.pod.clone();
        let (_, bubble) = bench.open(|window, cx| SpeechBubble::new(pod, window, cx));
        let shown = |bench: &Bench| bubble.read_with(&bench.cx, |bubble, _| bubble.words());
        let said = |text: &str| Some(Speech::Said(text.to_owned()));

        bench.turn("one", w::Outcome::Running);
        assert_eq!(shown(&bench), Some(Speech::Thinking));
        bench.reply("one", "はい。");
        assert_eq!(shown(&bench), said("はい。"));
        bench.turn("one", w::Outcome::Completed);
        bench.wait(Duration::from_secs(3));
        assert_eq!(shown(&bench), said("はい。"));
        bench.wait(Duration::from_secs(20));
        assert_eq!(shown(&bench), None);

        bench.turn("two", w::Outcome::Running);
        bench.reply("two", "長い");
        bubble.update(&mut bench.cx, SpeechBubble::dismiss);
        bench.reply("two", "話");
        assert_eq!(shown(&bench), None);
        bench.turn("two", w::Outcome::Completed);
        assert_eq!(shown(&bench), None);
        bench.turn("three", w::Outcome::Running);
        assert_eq!(shown(&bench), Some(Speech::Thinking));
    }

    /// What one companion said is never left in the mouth of another.
    #[gpui::test]
    fn the_words_go_with_who_said_them(cx: &mut TestAppContext) {
        let mut bench = Bench::new(drawing("ene"), cx);
        let pod = bench.pod.clone();
        let (_, bubble) = bench.open(|window, cx| SpeechBubble::new(pod, window, cx));
        bench.turn("one", w::Outcome::Running);
        bench.reply("one", "はい。");
        bench.turn("one", w::Outcome::Completed);
        let pod = bench.pod.clone();
        pod.update(&mut bench.cx, |pod, cx| pod.select("mina".into(), cx));
        bench.cx.run_until_parked();
        assert_eq!(
            bubble.read_with(&bench.cx, |bubble, _| bubble.words()),
            None
        );
    }
}
