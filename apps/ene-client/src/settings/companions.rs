//! `コンパニオン`: characters, the companions built on them and their editors.
//!
//! A character supplies the persona, avatar and voice defaults. A companion owns
//! its name, model assignments, residency, and avatar and voice overrides.
//! Every editor expands inline under
//! its own row, and new items open where the `+` was pressed.

use super::{character_form, *};
use crate::ui::widgets::{ButtonStyle, StatusTone};

/// The chapter body: header, collapsible create/import panels, then the lists.
pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    active: &str,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let header = widgets::chapter_header(
        "コンパニオン",
        "キャラクターの性格・姿・声と、一緒に過ごすコンパニオンを設定します。",
        &theme,
    );
    let create_panel = settings
        .creating(Form::Character)
        .then(|| character_form::render(settings, snapshot, cx));
    let import_open = settings.creating(Form::Package);
    let companions = snapshot
        .companions
        .iter()
        .map(|companion| companion_row(settings, snapshot, companion, active, &theme, cx));
    let characters = snapshot
        .characters
        .iter()
        .map(|character| characters::row(settings, snapshot, character, &theme, cx));
    div()
        .w_full()
        .v_flex()
        .gap(px(16.))
        .child(header)
        .child(widgets::section_heading(
            "コンパニオン",
            Some(add_companion(snapshot, settings, cx)),
            &theme,
        ))
        .when(settings.creating(Form::Companion), |body| {
            body.child(new_companion_form(settings, snapshot, &theme, cx))
        })
        .child(
            div()
                .w_full()
                .v_flex()
                .gap(px(10.))
                .when(snapshot.companions.is_empty(), |list| {
                    list.child(widgets::card(&theme).child(empty_line(
                        if snapshot.characters.is_empty() {
                            "下の「キャラクターを追加」で作成すると、コンパニオンに選べます。"
                        } else {
                            "登録されているコンパニオンはありません。"
                        },
                        &theme,
                    )))
                })
                .children(companions),
        )
        .child(widgets::section_heading(
            "キャラクター",
            Some(character_actions(settings, cx)),
            &theme,
        ))
        .children(import_open.then(|| forms::form_body(settings, Form::Package, cx)))
        .children(create_panel)
        .child(
            div()
                .w_full()
                .v_flex()
                .gap(px(10.))
                .when(snapshot.characters.is_empty(), |list| {
                    list.child(widgets::card(&theme).child(empty_line(
                        "キャラクターがいません。「キャラクターを追加」から作成してください。",
                        &theme,
                    )))
                })
                .children(characters),
        )
}

fn empty_line(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .px(px(16.))
        .py(px(18.))
        .text_xs()
        .text_color(theme.ink_muted)
        .child(text)
        .into_any_element()
}

fn character_actions(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let creating = settings.creating(Form::Character);
    let importing = settings.creating(Form::Package);
    div()
        .h_flex()
        .gap(px(8.))
        .child(widgets::action_button(
            "comp-toggle-import",
            if importing {
                "読込を閉じる"
            } else {
                "読み込む"
            },
            ButtonStyle::new(if importing { Tone::Soft } else { Tone::Ghost }).icon(Icon::Upload),
            cx,
            move |window, gpui, cx| {
                if window.editor().creating(Form::Package) {
                    window.editor().close_form();
                } else {
                    window.editor().character = w::Character::default();
                    let specs = [FieldSpec::line("パッケージファイルパス", String::new())];
                    let settings = window.editor();
                    settings.open(Form::Package, String::new(), specs, gpui, cx);
                }
                cx.notify();
            },
        ))
        .child(widgets::action_button(
            "comp-toggle-create",
            if creating {
                "閉じる"
            } else {
                "キャラクターを追加"
            },
            {
                let style = ButtonStyle::new(if creating { Tone::Ghost } else { Tone::Primary });
                if creating {
                    style
                } else {
                    style.icon(Icon::Plus)
                }
            },
            cx,
            move |window, gpui, cx| {
                if window.editor().creating(Form::Character) {
                    window.editor().close_form();
                } else {
                    character_form::open_new(window, gpui, cx);
                }
                cx.notify();
            },
        ))
        .into_any_element()
}

fn add_companion(snapshot: &w::Snapshot, settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let open = settings.creating(Form::Companion);
    widgets::action_button(
        "add-companion",
        if open {
            "閉じる"
        } else {
            "コンパニオンを追加"
        },
        ButtonStyle::new(if open { Tone::Ghost } else { Tone::Primary })
            .icon(if open { Icon::Close } else { Icon::Plus })
            .enabled(open || !snapshot.characters.is_empty()),
        cx,
        move |window, gpui, cx| {
            if open {
                window.editor().close_form();
            } else {
                let companion = match window.characters() {
                    [] => return,
                    [character] => w::Companion {
                        character_id: character.id.clone(),
                        name: default_name(character),
                        ..Default::default()
                    },
                    _ => w::Companion::default(),
                };
                let specs = [FieldSpec::line("名前", companion.name.clone())];
                let settings = window.editor();
                settings.companion = companion;
                settings.open(Form::Companion, String::new(), specs, gpui, cx);
            }
            cx.notify();
        },
    )
}

/// The name a new companion takes from its character.
fn default_name(character: &w::Character) -> String {
    format!("{}のコンパニオン", character.profile.name)
}

fn new_companion_form(
    settings: &Settings,
    snapshot: &w::Snapshot,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let choices = snapshot
        .characters
        .iter()
        .map(|character| Choice {
            value: character.id.clone(),
            label: character.profile.name.clone(),
            detail: None,
        })
        .collect();
    let select = widgets::deferred_value(cx, |window, id: &String, gpui, cx| {
        let Some(character) = window.characters().iter().find(|c| c.id == *id) else {
            return;
        };
        let name = default_name(character);
        let settings = window.editor();
        let old_name = settings.companion.name.clone();
        if settings
            .fields
            .first()
            .is_some_and(|(_, field)| field.text(cx) == old_name)
        {
            settings.set_field_value(0, name.clone(), gpui, cx);
        }
        settings.companion.character_id.clone_from(id);
        settings.companion.name = name;
        settings.form_error = None;
        cx.notify();
    });
    widgets::card(theme)
        .p(px(16.))
        .gap(px(10.))
        .child(widgets::labeled_field(
            "キャラクター",
            Picker {
                id: "companion-character",
                selected: settings.companion.character_id.clone(),
                placeholder: "キャラクターを選ぶ",
                choices,
                on_select: select,
            },
            theme,
        ))
        .child(forms::form_body(settings, Form::Companion, cx))
        .into_any_element()
}

/// One companion card: identity, residency switch, actions and the editor.
fn companion_row(
    settings: &Settings,
    snapshot: &w::Snapshot,
    companion: &w::Companion,
    active: &str,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = companion.id.clone();
    let resident = is_resident(snapshot, companion);
    let row = div()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .h_flex()
        .justify_between()
        .gap(px(12.))
        .child(identity(snapshot, companion, active, theme))
        .child(controls(settings, companion, resident, theme, cx));
    let editor = settings
        .editing(Form::Companion, &id)
        .then(|| forms::form_body(settings, Form::Companion, cx));
    widgets::card(theme)
        .child(row)
        .children(editor.map(|editor| widgets::expansion_fence(theme, editor)))
        .into_any_element()
}

/// The left column: the name with its `表示中` pill and the character it uses.
fn identity(
    snapshot: &w::Snapshot,
    companion: &w::Companion,
    active: &str,
    theme: &Theme,
) -> AnyElement {
    let is_current = companion.id == active;
    let character_name = snapshot
        .characters
        .iter()
        .find(|character| character.id == companion.character_id)
        .map_or("未設定", |character| character.profile.name.as_str())
        .to_owned();
    div()
        .flex_1()
        .min_w_0()
        .v_flex()
        .gap(px(2.))
        .child(
            div()
                .h_flex()
                .gap(px(8.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .truncate()
                        .child(companion.name.clone()),
                )
                .when(is_current, |line| {
                    line.child(StatusTone::Ok.pill("表示中", theme))
                }),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .truncate()
                .child(format!("キャラクター: {character_name}")),
        )
        .into_any_element()
}

/// The right column: the residency switch, the editor toggle and delete.
fn controls(
    settings: &Settings,
    companion: &w::Companion,
    resident: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let editing = settings.editing(Form::Companion, &companion.id);
    div()
        .flex_none()
        .h_flex()
        .gap(px(8.))
        .child(residency_switch(companion, resident, theme, cx))
        .child(action_menu::menu(
            format!("companion-menu-{}", companion.id),
            format!("{}の操作", companion.name),
            vec![
                edit_button(companion, editing, cx),
                delete_button(companion, cx),
            ],
        ))
        .into_any_element()
}

/// The `常駐` caption and the switch that moves this companion in or out.
fn residency_switch(
    companion: &w::Companion,
    resident: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = companion.id.clone();
    let target = companion.clone();
    div()
        .h_flex()
        .gap(px(6.))
        .child(
            div()
                .text_xs()
                .text_color(if resident {
                    theme.mint_fg
                } else {
                    theme.ink_muted
                })
                .child(if resident { "常駐中" } else { "常駐" }),
        )
        .child(crate::ui::widgets::toggle_switch(
            format!("companion-resident-{id}"),
            resident,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.apply_settings(save::resident_action(&target, !resident), cx);
                if !resident {
                    window.apply_settings(Action::Activate(target.id.clone()), cx);
                }
            }),
        ))
        .into_any_element()
}

/// Opens and closes the inline companion editor.
fn edit_button(
    companion: &w::Companion,
    editing: bool,
    cx: &Context<Window>,
) -> action_menu::Command {
    let id = companion.id.clone();
    let draft = companion.clone();
    action_menu::Command::new(
        if editing {
            "編集を閉じる"
        } else {
            "コンパニオンを編集"
        },
        Icon::SlidersVertical,
        cx,
        {
            let target = id;
            move |window, gpui, cx| {
                if window.editor().editing(Form::Companion, &target) {
                    window.editor().close_form();
                } else {
                    let specs = companion_fields(&draft);
                    let settings = window.editor();
                    settings.companion = draft.clone();
                    settings.open(Form::Companion, target.clone(), specs, gpui, cx);
                }
                cx.notify();
            }
        },
    )
}

fn companion_fields(companion: &w::Companion) -> Vec<FieldSpec> {
    let body = &companion.avatar_override;
    let voice = &companion.voice_override;
    let position = body.position.as_option();
    let number = |value: Option<f32>| value.map_or_default(|value| value.to_string());
    vec![
        FieldSpec::line("名前", companion.name.clone()),
        FieldSpec::line(
            "VRM パス（空欄でキャラクター設定を使用）",
            body.model.clone().unwrap_or_default(),
        ),
        FieldSpec::line(
            "モニター名（任意）",
            body.monitor.clone().unwrap_or_default(),
        ),
        FieldSpec::line("初期位置 X（任意）", number(position.map(|p| p.x))),
        FieldSpec::line("初期位置 Y（任意）", number(position.map(|p| p.y))),
        FieldSpec::line("表示サイズ（50〜200%、任意）", number(body.size_percent)),
        FieldSpec::line(
            "話者 ID（空欄でキャラクター設定を使用）",
            voice.speaker.clone().unwrap_or_default(),
        ),
        FieldSpec::line("話速（0.5〜2.0、任意）", number(voice.speed)),
        FieldSpec::line("音高（-0.15〜0.15、任意）", number(voice.pitch)),
        FieldSpec::line(
            "調子（スタイル名・任意）",
            voice.style.clone().unwrap_or_default(),
        ),
    ]
}

/// Deletes the companion, arming first and executing on the second press.
fn delete_button(companion: &w::Companion, cx: &Context<Window>) -> action_menu::Command {
    let id = companion.id.clone();
    let name = companion.name.clone();
    let revision = companion.revision;
    action_menu::Command::new(
        "コンパニオンを削除",
        Icon::Trash,
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("コンパニオンを削除しますか？", name.clone()),
                Action::DeleteCompanion(w::DeleteRequest {
                    id: id.clone(),
                    mutation: mutation(revision),
                    ..Default::default()
                }),
                gpui,
                cx,
            );
        },
    )
}

/// The residency the row shows: the persisted intent or a live activation.
fn is_resident(snapshot: &w::Snapshot, companion: &w::Companion) -> bool {
    companion.resident
        || snapshot
            .activations
            .iter()
            .any(|activation| activation.companion_id == companion.id)
}
