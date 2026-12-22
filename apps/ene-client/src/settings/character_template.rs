//! Optional starter personas for a new companion.

use super::*;

pub(super) fn row(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let values: Vec<_> = settings
        .fields
        .iter()
        .take(4)
        .map(|(_, field)| field.text(cx))
        .collect();
    let selected = STARTERS.iter().find(|starter| values == starter.fields());
    let select = widgets::deferred_value(cx, |window, id: &String, gpui, cx| {
        if let Some(starter) = STARTERS.iter().find(|starter| starter.id == id) {
            for (index, value) in starter.fields().into_iter().enumerate() {
                window
                    .editor()
                    .set_field_value(index, value.to_owned(), gpui, cx);
            }
            cx.notify();
        }
    });
    widgets::labeled_field(
        "性格の雛形（任意）",
        Picker {
            id: "character-starter".into(),
            selected: selected.map_or("", |s| s.id).to_owned(),
            placeholder: "雛形を選ぶ",
            choices: STARTERS
                .iter()
                .map(|starter| Choice {
                    value: starter.id.to_owned(),
                    label: starter.name.to_owned(),
                    detail: Some(starter.persona.to_owned()),
                })
                .collect(),
            on_select: select,
        },
        &Theme::strawberry_milk(),
    )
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
    fn fields(&self) -> [&'static str; 4] {
        [self.name, self.persona, self.speech, self.facets]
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
