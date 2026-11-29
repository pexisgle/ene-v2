//! The starter persona chips that fill the create form in one click.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Starter persona chips that fill the create form in one click.
pub(super) fn row(cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let chips = STARTERS.iter().map(|starter| {
        let specs = starter.fields();
        widgets::action_button(
            format!("character-template-{}", starter.id),
            starter.name,
            ButtonStyle::new(Tone::Soft).icon(Icon::Sparkles),
            cx,
            move |window, gpui, cx| {
                for (index, value) in &specs {
                    window
                        .editor()
                        .set_field_value(*index, value.clone(), gpui, cx);
                }
                cx.notify();
            },
        )
    });
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("雛形を反映:"),
        )
        .children(chips)
        .into_any_element()
}

/// One starter persona template.
struct Starter {
    id: &'static str,
    name: &'static str,
    persona: &'static str,
    speech: &'static str,
    facets: &'static str,
}

impl Starter {
    /// The field writes this template performs, in `(index, value)` pairs.
    fn fields(&self) -> Vec<(usize, String)> {
        vec![
            (0, self.name.to_owned()),
            (1, self.persona.to_owned()),
            (2, self.speech.to_owned()),
            (3, self.facets.to_owned()),
        ]
    }
}

const STARTERS: [Starter; 3] = [
    Starter {
        id: "ene",
        name: "ene",
        persona: "相手の気持ちに寄り添い、率直に話す小さな相棒。",
        speech: "やわらかく、少しだけいたずらっぽい口調。",
        facets: "好奇心旺盛\n世話焼き\n素直",
    },
    Starter {
        id: "shizuka",
        name: "しずか",
        persona: "落ち着いて相手の話を最後まで聞く聞き上手。",
        speech: "静かで丁寧、語尾は控えめ。",
        facets: "慎重\n共感力が高い\n観察眼",
    },
    Starter {
        id: "kai",
        name: "カイ",
        persona: "作業を前に進めることを最優先する相棒。",
        speech: "短く歯切れよく、結論から話す。",
        facets: "決断が速い\n整理整頓\n冗談好き",
    },
];
