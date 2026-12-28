//! What was said, as the pod shows it.

use super::{Pod, Speech};
use crate::host::Earlier;
use ene_rpc as w;
use gpui::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _,
    component::{
        Sizable as _,
        bubble::{Bubble, BubbleVariant},
        button::{Button, ButtonVariants as _},
        message::MessageAlignment,
        shimmer::ShimmerText,
        text::TextView,
    },
    div, px,
};

/// The words of a companion. Links open in the browser, and no picture is
/// fetched from the network.
pub(super) fn markdown(id: impl Into<gpui::ElementId>, text: String) -> AnyElement {
    TextView::markdown(id, text)
        .selectable(true)
        .image_source(|_| gpui::ImageSource::Custom(std::sync::Arc::new(|_, _| None)))
        .on_link_click(|url, _, _, cx| {
            if url.starts_with("https://") || url.starts_with("http://") {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

/// What a companion is saying, or that it still thinks about it.
pub(super) fn speech(id: &'static str, speech: Speech) -> AnyElement {
    match speech {
        Speech::Thinking => ShimmerText::new("考えています…").into_any_element(),
        Speech::Said(text) => markdown(id, text),
    }
}

impl Pod {
    /// The words of the companion as they come, or its last ones.
    pub(super) fn latest_words(&self, cx: &App) -> Option<AnyElement> {
        let said = || {
            let last = self.conversation(cx).messages().next_back()?;
            (last.role != w::message::Role::User).then(|| Speech::Said(last.text.clone()))
        };
        let words = self.speech(cx).or_else(said)?;
        let words = div()
            .id("latest-words")
            .max_h(px(200.))
            .overflow_y_scroll()
            .text_sm()
            .child(speech("latest-words", words));
        Some(words.into_any_element())
    }

    pub(super) fn whole_conversation(&self, cx: &mut Context<Self>) -> AnyElement {
        let conversation = self.conversation(cx);
        // A list that grows upward stays at its end, so it is filled from there.
        let latest = conversation
            .reply()
            .map(|reply| bubble(false).child(speech("reply", Speech::of(reply))));
        let messages = conversation.messages().rev().map(|message| {
            let own = message.role == w::message::Role::User;
            let text = message.text.clone();
            bubble(own).child(if own {
                text.into_any_element()
            } else {
                markdown(message.id.clone(), text)
            })
        });
        let earlier = matches!(conversation.earlier, Earlier::Before(_)).then(|| {
            Button::new("earlier")
                .ghost()
                .small()
                .flex_none()
                .label("以前の会話を表示")
                .on_click(cx.listener(|pod, _, _, cx| pod.read_earlier(cx)))
        });
        div()
            .id("conversation")
            .h(px(440.))
            .min_h_0()
            .flex()
            .flex_col_reverse()
            .gap_2()
            .overflow_y_scroll()
            .children(latest)
            .children(messages)
            .children(earlier)
            .into_any_element()
    }
}

fn bubble(own: bool) -> Bubble {
    let (variant, side) = if own {
        (BubbleVariant::Tinted, MessageAlignment::End)
    } else {
        (BubbleVariant::Muted, MessageAlignment::Start)
    };
    Bubble::new().with_variant(variant).alignment(side)
}
