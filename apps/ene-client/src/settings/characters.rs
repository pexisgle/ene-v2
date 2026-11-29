//! The character list of `コンパニオン`: identity, actions and the inline
//! persona editor.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// One character card: identity, actions and the inline persona editor.
pub(super) fn row(
    settings: &Settings,
    snapshot: &w::Snapshot,
    character: &w::Character,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = character.id.clone();
    let editing = settings.editing(Form::Character, &id);
    let row = div()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(identity(character, theme))
        .child(actions(snapshot, character, editing, cx));
    let editor = settings
        .editing(Form::Character, &id)
        .then(|| character_form::render(settings, snapshot, cx));
    widgets::card(theme)
        .child(row)
        .children(editor.map(|editor| widgets::expansion_fence(theme, editor)))
        .when(
            settings.editing(Form::Companion, &format!("new-companion/{id}"))
                || settings.editing(Form::Package, &id),
            |card| {
                card.child(widgets::expansion_fence(
                    theme,
                    forms::form_body(settings, cx),
                ))
            },
        )
        .into_any_element()
}

/// The left column: the name over the persona and avatar summary.
fn identity(character: &w::Character, theme: &Theme) -> AnyElement {
    let avatar = if character.avatar.is_empty() {
        "アバター未設定".to_owned()
    } else {
        format!("VRM: {}", character.avatar)
    };
    let persona = character.profile.persona.clone();
    let summary = if persona.is_empty() {
        avatar
    } else {
        format!("{persona} ・ {avatar}")
    };
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .truncate()
                .child(character.profile.name.clone()),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .truncate()
                .child(summary),
        )
        .into_any_element()
}

/// The right column: edit, create a companion, export, preview and delete.
fn actions(
    snapshot: &w::Snapshot,
    character: &w::Character,
    editing: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let in_use = snapshot
        .companions
        .iter()
        .any(|companion| companion.character_id == character.id);
    div()
        .flex_none()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .child(edit_button(character, editing, cx))
        .child(companion_button(character, cx))
        .child(export_button(character, cx))
        .when_some(dialogue_model(snapshot, character), |line, model| {
            line.child(preview_button(character, &model, cx))
        })
        .child(delete_button(character, in_use, cx))
        .into_any_element()
}

/// Opens and closes the inline persona editor of this character.
fn edit_button(character: &w::Character, editing: bool, cx: &Context<Window>) -> AnyElement {
    let id = character.id.clone();
    widgets::action_button(
        format!("{id}-character"),
        if editing { "閉じる" } else { "編集" },
        ButtonStyle::new(if editing { Tone::Soft } else { Tone::Ghost }),
        cx,
        {
            let target = id.clone();
            let character = character.clone();
            move |window, gpui, cx| {
                if window.editor().editing(Form::Character, &target) {
                    window.editor().close_form();
                } else {
                    character_form::open_existing(
                        window,
                        character.clone(),
                        target.clone(),
                        gpui,
                        cx,
                    );
                }
                cx.notify();
            }
        },
    )
}

/// Opens a fresh companion draft bound to this character.
fn companion_button(character: &w::Character, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        format!("{}-new-companion", character.id),
        "コンパニオンを作成",
        ButtonStyle::new(Tone::Ghost).icon(Icon::Plus),
        cx,
        {
            let character = character.clone();
            move |window, gpui, cx| {
                let companion = w::Companion {
                    character_id: character.id.clone(),
                    name: format!("{}のコンパニオン", character.profile.name),
                    ..Default::default()
                };
                let target = format!("new-companion/{}", character.id);
                let specs = [FieldSpec::line("名前", companion.name.clone())];
                let settings = window.editor();
                settings.companion = companion;
                settings.open(Form::Companion, target, specs, gpui, cx);
                cx.notify();
            }
        },
    )
}

/// Opens the package form that writes this character out to disk.
fn export_button(character: &w::Character, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        format!("{}-export", character.id),
        "書き出し",
        ButtonStyle::new(Tone::Ghost).icon(Icon::Download),
        cx,
        {
            let character = character.clone();
            move |window, gpui, cx| {
                let subject = character.id.clone();
                let settings = window.editor();
                settings.character = character.clone();
                settings.export_profile = true;
                settings.export_avatar = true;
                settings.export_voice = true;
                let specs = [FieldSpec::line("保存先ファイルパス", String::new())];
                settings.open(Form::Package, subject, specs, gpui, cx);
                cx.notify();
            }
        },
    )
}

/// Asks the host for one reply from the companion's dialogue model.
fn preview_button(
    character: &w::Character,
    model: &w::ModelSelection,
    cx: &Context<Window>,
) -> AnyElement {
    let profile = character.profile.clone();
    let model = model.clone();
    widgets::action_button(
        format!("{}-preview", character.id),
        "応答を試す",
        ButtonStyle::new(Tone::Soft).icon(Icon::Sparkles),
        cx,
        move |window, _, cx| {
            window.apply_settings(
                Action::Preview(w::PreviewRequest {
                    profile: profile.clone(),
                    model: Some(model.clone()).into(),
                    input: "初対面です。簡単に自己紹介をお願いします。".into(),
                    ..Default::default()
                }),
                cx,
            );
        },
    )
}

/// Deletes the character once the confirmation card is answered.
fn delete_button(character: &w::Character, in_use: bool, cx: &Context<Window>) -> AnyElement {
    let id = character.id.clone();
    let name = character.profile.name.clone();
    let revision = character.revision;
    widgets::action_button(
        format!("{id}-character-delete"),
        "削除",
        ButtonStyle::new(Tone::Danger)
            .icon(Icon::Trash)
            .enabled(!in_use),
        cx,
        {
            let id = id.clone();
            let name = name.clone();
            move |window, gpui, cx| {
                let title = format!("キャラクター「{name}」を削除しますか？");
                window.confirm_action(
                    (&title, None, "削除"),
                    Action::DeleteCharacter(w::DeleteRequest {
                        id: id.clone(),
                        mutation: mutation(revision),
                        ..Default::default()
                    }),
                    gpui,
                    cx,
                );
            }
        },
    )
}

/// The dialogue model of the companion standing in for this character.
fn dialogue_model(snapshot: &w::Snapshot, character: &w::Character) -> Option<w::ModelSelection> {
    snapshot
        .companions
        .iter()
        .find(|companion| companion.character_id == character.id)
        .or_else(|| snapshot.companions.first())
        .and_then(|companion| {
            companion
                .models
                .iter()
                .find(|model| model.role == Role::Dialogue)
        })
        .cloned()
}
