//! The inline character editor: persona, avatar, voice binding and tuning.
//!
//! New characters get starter templates (`ene`, `しずか`, `カイ`) and can be
//! previewed through `HostService::Preview` before they are saved.

use super::{
    dropdown::{self, Choice, PickerSpec},
    *,
};
use crate::ui::widgets::ButtonStyle;

/// Field labels for the character editor, in field-index order.
const LABELS: [&str; 12] = [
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
    "音高（-0.15〜0.15）",
    "調子（スタイル名・任意）",
];
/// Field index of the avatar path.
const AVATAR: usize = 7;
/// Field index of the speaker identifier.
const VOICE: usize = 8;
/// Field index of the speaking rate.
const SPEED: usize = 9;
/// Field index of the pitch offset.
const PITCH: usize = 10;
/// Field index of the intonation style.
const STYLE: usize = 11;

/// The field specs a character editor starts from.
fn specs(character: &w::Character) -> Vec<FieldSpec> {
    let profile = &character.profile;
    let tuning = character.voice_tuning.as_option();
    let speed = tuning.map_or(1.0, |tuning| tuning.speed);
    let pitch = tuning.map_or(0.0, |tuning| tuning.pitch);
    let style = tuning.map_or_else(String::new, |tuning| tuning.style.clone());
    vec![
        FieldSpec::line(LABELS[0], profile.name.clone()),
        FieldSpec::multi(LABELS[1], profile.persona.clone(), 3),
        FieldSpec::multi(LABELS[2], profile.speech.clone(), 2),
        FieldSpec::multi(LABELS[3], profile.facets.join("\n"), 3),
        FieldSpec::multi(LABELS[4], profile.examples.join("\n"), 3),
        FieldSpec::multi(LABELS[5], profile.background.join("\n"), 3),
        FieldSpec::multi(LABELS[6], profile.expressions.join("\n"), 2),
        FieldSpec::line(LABELS[AVATAR], character.avatar.clone()),
        FieldSpec::line(LABELS[VOICE], character.voice.clone()),
        FieldSpec::line(LABELS[SPEED], format!("{speed:.2}")),
        FieldSpec::line(LABELS[PITCH], format!("{pitch:.2}")),
        FieldSpec::line(LABELS[STYLE], style),
    ]
}

/// Opens the editor for a brand new character.
pub(super) fn open_new(
    window: &mut Window,
    character: w::Character,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let specs = specs(&character);
    let settings = window.editor();
    settings.character = character;
    settings.open(Form::Character, String::new(), specs, gpui, cx);
}

/// Opens the editor for an existing character, anchored under its row.
pub(super) fn open_existing(
    window: &mut Window,
    character: w::Character,
    target: String,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let specs = specs(&character);
    let settings = window.editor();
    settings.character = character;
    settings.open(Form::Character, target, specs, gpui, cx);
}

/// The editor body, drawn inside the row's expansion fence.
pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    cx: &Context<Window>,
) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let creating = settings.creating(Form::Character);
    let templates = creating.then(|| character_template::row(cx));
    let fields: Vec<AnyElement> = (0..settings.fields.len())
        .map(|index| match index {
            AVATAR => avatar_field(settings, index, "assets/ENE.vrm", cx),
            VOICE => voice_field(settings, index, false, cx),
            SPEED | PITCH => tuning_field(settings, index, cx),
            _ => plain_field(settings, index),
        })
        .collect();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .children(templates)
        .children(fields)
        .when_some(preview_reply(settings, &theme), gpui::ParentElement::child)
        .child(form_actions(settings, snapshot, creating, cx))
        .into_any_element()
}

fn plain_field(settings: &Settings, index: usize) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    let caption = LABELS.get(index).copied().unwrap_or(label);
    widgets::labeled_field(caption, input.render(), &theme)
}

/// Avatar path with the OS file picker and a reset to the bundled model.
pub(super) fn avatar_field(
    settings: &Settings,
    index: usize,
    default_model: &'static str,
    cx: &Context<Window>,
) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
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
                        .flex()
                        .flex_row()
                        .items_center()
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
                            if default_model.is_empty() {
                                "引き継ぐ"
                            } else {
                                "標準に戻す"
                            },
                            ButtonStyle::new(Tone::Ghost).icon(Icon::Refresh),
                            cx,
                            move |window, gpui, cx| {
                                window.editor().set_field_value(
                                    index,
                                    default_model.into(),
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
pub(super) fn voice_field(
    settings: &Settings,
    index: usize,
    inherit: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    let choices: Vec<Choice> = settings.speaker_choices();
    let selected = input.text(cx);
    let query = settings.picker_query(cx);
    let key = "character-voice";
    let open = settings.picker_open(key);
    let spec = PickerSpec {
        id: key.to_owned(),
        selected: &selected,
        placeholder: if inherit {
            "キャラクター設定を使用"
        } else {
            "接続の既定を使用"
        },
        empty_label: "有効な音声接続から話者を取得できませんでした",
        choices: &choices,
        query: &query,
        open,
        enabled: true,
    };
    let toggle = widgets::deferred(cx, move |window, gpui, cx| {
        window.editor().toggle_picker(key, gpui, cx);
        cx.notify();
    });
    let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
        window
            .editor()
            .set_field_value(index, value.clone(), gpui, cx);
        window.editor().close_picker();
        cx.notify();
    });
    let picker = dropdown::picker(&spec, Some(settings.picker_state()), &theme, toggle, select);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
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
                    ButtonStyle::new(Tone::Ghost).icon(Icon::Refresh),
                    cx,
                    |window, _, cx| window.request_speakers(cx),
                )),
        )
        .when(!choices.is_empty(), |this| this.child(picker))
        .when(inherit || choices.is_empty(), |this| {
            this.child(input.render())
        })
        .into_any_element()
}

/// A numeric tuning field flanked by `−` / `＋` steppers.
fn tuning_field(settings: &Settings, index: usize, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    let current = input
        .text(cx)
        .parse::<f32>()
        .unwrap_or(if index == SPEED { 1.0 } else { 0.0 });
    let (step, low, high) = if index == SPEED {
        (0.05_f32, 0.5_f32, 2.0_f32)
    } else {
        (0.01_f32, -0.15_f32, 0.15_f32)
    };
    let down = format!("{:.2}", (current - step).clamp(low, high));
    let up = format!("{:.2}", (current + step).clamp(low, high));
    let caption = LABELS.get(index).copied().unwrap_or(label);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink_muted)
                .child(caption),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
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
        )
        .into_any_element()
}

fn preview_reply(settings: &Settings, theme: &Theme) -> Option<AnyElement> {
    let reply = &settings.preview_reply;
    if reply.is_empty() {
        return None;
    }
    Some(
        div()
            .w_full()
            .rounded(px(10.))
            .bg(theme.accent_soft)
            .px(px(12.))
            .py(px(8.))
            .text_xs()
            .text_color(theme.accent_soft_fg)
            .child(format!("プレビュー応答: {reply}"))
            .into_any_element(),
    )
}

fn form_actions(
    settings: &Settings,
    snapshot: &w::Snapshot,
    creating: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let model = snapshot
        .companions
        .first()
        .and_then(|companion| {
            companion
                .models
                .iter()
                .find(|model| model.role == Role::Dialogue)
        })
        .cloned();
    let can_preview = model.is_some() && !settings.preview_pending;
    let pending = settings.preview_pending;
    let label = if pending {
        "試用中…"
    } else {
        "プレビュー"
    };
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(8.))
        .child(widgets::action_button(
            "character-preview",
            label,
            ButtonStyle::new(Tone::Soft)
                .icon(Icon::Sparkles)
                .enabled(can_preview),
            cx,
            move |window, _, cx| {
                let Some(model) = model.clone() else { return };
                let profile = profile_from(window.editor(), cx);
                if profile.name.trim().is_empty() {
                    return;
                }
                window.editor().preview_pending = true;
                window.apply_settings(
                    Action::Preview(w::PreviewRequest {
                        profile: Some(profile).into(),
                        model: Some(model).into(),
                        input: "初対面です。簡単に自己紹介をお願いします。".into(),
                        ..Default::default()
                    }),
                    cx,
                );
            },
        ))
        .child(widgets::action_button(
            "character-cancel",
            "閉じる",
            ButtonStyle::new(Tone::Ghost),
            cx,
            move |window, _, cx| {
                window.editor().close_form();
                if creating {
                    window.editor().panels.create_companion = false;
                }
                cx.notify();
            },
        ))
        .child(widgets::action_button(
            "character-save",
            "保存",
            ButtonStyle::new(Tone::Primary).icon(Icon::Check),
            cx,
            move |window, _, cx| {
                if profile_from(window.editor(), cx).name.trim().is_empty() {
                    return;
                }
                let actions = save::save_form(window.editor(), Form::Character, cx);
                if actions.is_empty() {
                    return;
                }
                window.editor().panels.create_companion = false;
                for action in actions {
                    window.apply_settings(action, cx);
                }
            },
        ))
        .into_any_element()
}

/// The profile the preview request sends, read from the open drafts.
fn profile_from(settings: &Settings, cx: &App) -> w::Profile {
    let field = |index: usize| {
        settings
            .fields
            .get(index)
            .map_or_else(String::new, |(_, field)| field.text(cx))
    };
    let lines = |index: usize| -> Vec<String> {
        field(index)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    };
    w::Profile {
        name: field(0),
        persona: field(1),
        speech: field(2),
        facets: lines(3),
        examples: lines(4),
        background: lines(5),
        expressions: lines(6),
        ..Default::default()
    }
}
