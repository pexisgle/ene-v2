//! The inline companion editor: name, persona, avatar and voice.
//!
//! A companion owns its copies of these. A new one can start from starter
//! templates and from any registered material, part by part.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Field labels for the companion editor, in field-index order.
const LABELS: [&str; 11] = [
    "名前",
    "人格の核",
    "話し方",
    "性格の側面（改行区切り）",
    "会話例（改行区切り）",
    "背景（改行区切り）",
    "表現の語彙（改行区切り）",
    "VRM パス",
    "声（話者）",
    "話速（0.5〜2.0）",
    "声の設定（JSON）",
];
/// Field index of the avatar path.
const AVATAR: usize = 7;
/// Field index of the speaker identifier.
const VOICE: usize = 8;
/// Field index of the speaking rate.
const SPEED: usize = 9;
/// Field index of the speech model's own voice settings.
const PARAMS: usize = 10;

/// The values of the mind fields, name first.
fn mind(name: &str, profile: &w::Profile) -> [String; AVATAR] {
    [
        name.to_owned(),
        profile.persona.clone(),
        profile.speech.clone(),
        profile.facets.join("\n"),
        profile.examples.join("\n"),
        profile.background.join("\n"),
        profile.expressions.join("\n"),
    ]
}

/// The speech model a companion speaks with, whose voice the editor shows.
pub(super) fn speech_model(companion: &w::Companion) -> String {
    companion
        .models
        .iter()
        .find(|model| model.role == w::model_selection::Role::Synthesis)
        .map_or_else(String::new, |model| model.model.clone())
}

/// The values of the voice fields, speaker first.
fn voice(voice: Option<&w::Voice>) -> [String; 3] {
    [
        voice.map_or_else(String::new, |voice| voice.voice.clone()),
        format!("{:.2}", voice.and_then(|voice| voice.speed).unwrap_or(1.0)),
        voice.map_or_else(String::new, |voice| voice.params_json.clone()),
    ]
}

/// The voice `voices` holds for `model`.
fn voice_for<'a>(voices: &'a [w::Voice], model: &str) -> Option<&'a w::Voice> {
    voices.iter().find(|voice| voice.model == model)
}

/// The field specs a companion editor starts from.
fn specs(companion: &w::Companion) -> Vec<FieldSpec> {
    let [
        name,
        persona,
        speech,
        facets,
        examples,
        background,
        expressions,
    ] = mind(&companion.name, &companion.profile);
    let [speaker, speed, params] = voice(voice_for(&companion.voices, &speech_model(companion)));
    vec![
        FieldSpec::line(LABELS[0], name),
        FieldSpec::multi(LABELS[1], persona, 3),
        FieldSpec::multi(LABELS[2], speech, 2),
        FieldSpec::multi(LABELS[3], facets, 3),
        FieldSpec::multi(LABELS[4], examples, 3),
        FieldSpec::multi(LABELS[5], background, 3),
        FieldSpec::multi(LABELS[6], expressions, 2),
        FieldSpec::line(LABELS[AVATAR], companion.avatar.clone()),
        FieldSpec::line(LABELS[VOICE], speaker),
        FieldSpec::line(LABELS[SPEED], speed),
        FieldSpec::line(LABELS[PARAMS], params),
    ]
}

const BUNDLED_AVATAR: &str = "assets/characters/ene/ENE.vrm";

pub(super) fn open_new(window: &mut Window, gpui: &mut GpuiWindow, cx: &mut Context<Window>) {
    open(
        window,
        w::Companion {
            avatar: BUNDLED_AVATAR.into(),
            ..Default::default()
        },
        gpui,
        cx,
    );
}

pub(super) fn open(
    window: &mut Window,
    companion: w::Companion,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let specs = specs(&companion);
    let target = companion.id.clone();
    let settings = window.editor();
    settings.companion = companion;
    settings.open(Form::Companion, target, specs, gpui, cx);
}

/// Copies every part a material has into the open editor, so picking one
/// material after another combines their parts.
fn copy_material(window: &mut Window, id: &str, gpui: &mut GpuiWindow, cx: &mut Context<Window>) {
    let Some(material) = window.characters().iter().find(|c| c.id == id).cloned() else {
        return;
    };
    let mut values = Vec::new();
    if let Some(profile) = material.profile.as_option() {
        values.extend(mind(&material.name, profile).into_iter().enumerate());
    }
    if !material.avatar.is_empty() {
        values.push((AVATAR, material.avatar.clone()));
    }
    let settings = window.editor();
    // A material's voice for this companion's speech model, or else its first.
    let chosen = voice_for(&material.voices, &speech_model(&settings.companion))
        .or_else(|| material.voices.first());
    if chosen.is_some() {
        values.extend((VOICE..).zip(voice(chosen)));
    }
    for (index, value) in values {
        settings.set_field_value(index, value, gpui, cx);
    }
    cx.notify();
}

/// The material picker shown while a companion is being created.
fn materials(snapshot: &w::Snapshot, cx: &Context<Window>) -> AnyElement {
    let parts = |character: &w::Character| {
        let names = [
            (character.profile.is_set(), "心"),
            (!character.avatar.is_empty(), "姿"),
            (!character.voices.is_empty(), "声"),
        ];
        names
            .into_iter()
            .filter_map(|(present, name)| present.then_some(name))
            .collect::<Vec<_>>()
            .join("・")
    };
    widgets::labeled_field(
        "キャラクターから写す（任意）",
        Picker {
            id: "companion-material",
            selected: String::new(),
            placeholder: "キャラクターを選ぶ",
            choices: snapshot
                .characters
                .iter()
                .map(|character| Choice {
                    value: character.id.clone(),
                    label: character.name.clone(),
                    detail: Some(parts(character)),
                })
                .collect(),
            on_select: widgets::deferred_value(cx, |window, id: &String, gpui, cx| {
                copy_material(window, id, gpui, cx);
            }),
        },
        &Theme::strawberry_milk(),
    )
}

/// The editor body, drawn inside the row's expansion fence.
pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    cx: &Context<Window>,
) -> AnyElement {
    let creating = settings.creating(Form::Companion);
    let starters = creating.then(|| {
        div()
            .w_full()
            .v_flex()
            .gap(px(12.))
            .child(materials(snapshot, cx))
            .child(character_template::row(settings, cx))
    });
    let field = |index| match index {
        AVATAR => avatar_field(settings, index, cx),
        VOICE => voice_field(settings, index, cx),
        SPEED => speed_field(settings, index, cx),
        PARAMS => params_field(settings, index),
        _ => forms::plain_field(settings, index),
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(12.))
        .children(starters)
        .children((0..3).map(field))
        .child(forms::Detail::Personality.section(settings, cx, (3..AVATAR).map(field)))
        .child(forms::Detail::Avatar.section(settings, cx, std::iter::once_with(|| field(AVATAR))))
        .child(forms::Detail::Voice.section(settings, cx, (VOICE..=PARAMS).map(field)))
        .child(forms::footer(settings, Form::Companion, cx))
        .into_any_element()
}

/// Avatar path with the OS file picker and a reset to the bundled model.
fn avatar_field(settings: &Settings, index: usize, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(6.))
        .child(
            div()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink_muted)
                        .child(*label),
                )
                .child(
                    div()
                        .h_flex()
                        .gap(px(6.))
                        .child(widgets::action_button(
                            "pick-vrm",
                            "ファイルを選ぶ",
                            ButtonStyle::new(Tone::Soft),
                            cx,
                            move |window, gpui, cx| {
                                window.pick_path_for_field(
                                    index,
                                    gpui::PathPromptOptions {
                                        files: true,
                                        directories: false,
                                        multiple: false,
                                        prompt: Some("VRM ファイルを選ぶ".into()),
                                    },
                                    gpui,
                                    cx,
                                );
                            },
                        ))
                        .child(widgets::action_button(
                            "reset-vrm",
                            "標準に戻す",
                            ButtonStyle::new(Tone::Ghost).icon(Icon::RefreshCw),
                            cx,
                            move |window, gpui, cx| {
                                window.editor().set_field_value(
                                    index,
                                    BUNDLED_AVATAR.into(),
                                    gpui,
                                    cx,
                                );
                                cx.notify();
                            },
                        )),
                ),
        )
        .child(input.render())
        .into_any_element()
}

/// Speaker binding: a searchable VOICEVOX/TTS picker plus the raw identifier.
fn voice_field(settings: &Settings, index: usize, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    let choices: Vec<Choice> = settings.speaker_choices();
    let selected = input.text(cx);
    let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
        window
            .editor()
            .set_field_value(index, value.clone(), gpui, cx);
        cx.notify();
    });
    let empty = choices.is_empty();
    let picker = Picker {
        id: "companion-voice",
        placeholder: "接続の既定を使用",
        selected,
        choices,
        on_select: select,
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(6.))
        .child(
            div()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink_muted)
                        .child(*label),
                )
                .child(widgets::action_button(
                    "character-voice-refresh",
                    "話者一覧を取得",
                    ButtonStyle::new(Tone::Ghost).icon(Icon::RefreshCw),
                    cx,
                    |window, _, cx| window.request_speakers(cx),
                )),
        )
        .when(!empty, |this| this.child(picker))
        .when(empty, |this| this.child(input.render()))
        .into_any_element()
}

/// The voice settings JSON, with the keys the speech model reads beneath it.
fn params_field(settings: &Settings, index: usize) -> AnyElement {
    let keys = settings
        .voices
        .settings
        .iter()
        .map(|field| format!("{}（{}）", field.key, field.label))
        .collect::<Vec<_>>();
    let hint = if keys.is_empty() {
        "このモデルの声に設定はありません。".to_owned()
    } else {
        format!("使える項目: {}", keys.join("、"))
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(4.))
        .child(forms::plain_field(settings, index))
        .child(
            div()
                .text_xs()
                .text_color(Theme::strawberry_milk().ink_muted)
                .child(hint),
        )
        .into_any_element()
}

/// The speaking rate, flanked by `−` / `＋` steppers.
fn speed_field(settings: &Settings, index: usize, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    let current = input.text(cx).parse::<f32>().unwrap_or(1.0);
    let down = format!("{:.2}", (current - 0.05).clamp(0.5, 2.0));
    let up = format!("{:.2}", (current + 0.05).clamp(0.5, 2.0));
    let caption = LABELS.get(index).copied().unwrap_or(label);
    widgets::labeled_field(
        caption,
        div()
            .w_full()
            .h_flex()
            .gap(px(6.))
            .child(widgets::action_button(
                format!("character-step-down-{index}"),
                "−",
                ButtonStyle::new(Tone::Ghost),
                cx,
                move |window, gpui, cx| {
                    window
                        .editor()
                        .set_field_value(index, down.clone(), gpui, cx);
                    cx.notify();
                },
            ))
            .child(div().flex_1().min_w_0().child(input.render()))
            .child(widgets::action_button(
                format!("character-step-up-{index}"),
                "＋",
                ButtonStyle::new(Tone::Ghost),
                cx,
                move |window, gpui, cx| {
                    window.editor().set_field_value(index, up.clone(), gpui, cx);
                    cx.notify();
                },
            )),
        &theme,
    )
}
