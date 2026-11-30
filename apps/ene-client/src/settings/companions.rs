//! `コンパニオン`: characters, the companions built on them and their editors.
//!
//! A character supplies the persona, avatar and voice defaults. A companion owns
//! its name, model assignments, residency, and avatar and voice overrides.
//! Every editor expands inline under
//! its own row, and new items open where the `+` was pressed.

use super::{character_form, *};
use crate::ui::widgets::ButtonStyle;

/// The chapter body: header, collapsible create/import panels, then the lists.
pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    active: &str,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let header = header(settings, &theme, cx);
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
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(header)
        .children(import_open.then(|| forms::form_body(settings, cx)))
        .children(create_panel)
        .when_some(preview_box(settings, &theme), gpui::ParentElement::child)
        .child(widgets::section_heading("コンパニオン", None, &theme))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .when(snapshot.companions.is_empty(), |list| {
                    list.child(widgets::card(&theme).child(empty_line(
                        "登録されているコンパニオンはありません。",
                        &theme,
                    )))
                })
                .children(companions),
        )
        .child(widgets::section_heading(
            "キャラクター",
            Some(widgets::action_button(
                "new-character",
                "追加",
                ButtonStyle::new(Tone::Primary).icon(Icon::Plus),
                cx,
                |window, gpui, cx| {
                    window.editor().panels.create_companion = true;
                    let character = w::Character {
                        avatar: "assets/ENE.vrm".into(),
                        ..Default::default()
                    };
                    character_form::open_new(window, character, gpui, cx);
                    cx.notify();
                },
            )),
            &theme,
        ))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .when(snapshot.characters.is_empty(), |list| {
                    list.child(widgets::card(&theme).child(empty_line(
                        "キャラクターがいません。「追加」から作成してください。",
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

fn header(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let creating = settings.creating(Form::Character);
    let importing = settings.creating(Form::Package);
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(widgets::chapter_header(
            "コンパニオン",
            "キャラクター（心・姿・声）と、それを動かすコンパニオンを管理します。",
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(widgets::action_button(
                    "comp-toggle-import",
                    if importing {
                        "読込を閉じる"
                    } else {
                        "テンプレート読込"
                    },
                    ButtonStyle::new(if importing { Tone::Soft } else { Tone::Ghost })
                        .icon(Icon::Upload),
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
                        "新規作成"
                    },
                    {
                        let style =
                            ButtonStyle::new(if creating { Tone::Ghost } else { Tone::Primary });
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
                            window.editor().panels.create_companion = false;
                        } else {
                            window.editor().panels.create_companion = true;
                            let character = w::Character {
                                avatar: "assets/ENE.vrm".into(),
                                ..Default::default()
                            };
                            character_form::open_new(window, character, gpui, cx);
                        }
                        cx.notify();
                    },
                )),
        )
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
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(identity(snapshot, companion, active, theme))
        .child(controls(settings, companion, resident, theme, cx));
    let editor = settings
        .editing(Form::Companion, &id)
        .then(|| forms::form_body(settings, cx));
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
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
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
                    line.child(crate::ui::widgets::status_pill(
                        "表示中",
                        Some(theme.mint),
                        theme.mint_soft,
                        theme.mint_fg,
                    ))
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
    let armed = settings.delete_armed.as_deref() == Some(companion.id.as_str());
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(residency_switch(companion, resident, theme, cx))
        .child(edit_button(companion, editing, cx))
        .child(delete_button(companion, armed, cx))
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
        .flex()
        .flex_row()
        .items_center()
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
            widgets::deferred(cx, {
                let target = target.clone();
                move |window, _, cx| {
                    window.apply_settings(save::resident_action(&target, !resident), cx);
                    if !resident {
                        window.apply_settings(Action::Activate(target.id.clone()), cx);
                    }
                }
            }),
        ))
        .into_any_element()
}

/// Opens and closes the inline companion editor.
fn edit_button(companion: &w::Companion, editing: bool, cx: &Context<Window>) -> AnyElement {
    let id = companion.id.clone();
    let draft = companion.clone();
    widgets::action_button(
        format!("companion-edit-{id}"),
        if editing { "閉じる" } else { "編集" },
        ButtonStyle::new(if editing { Tone::Soft } else { Tone::Ghost }),
        cx,
        {
            let target = id.clone();
            let draft = draft.clone();
            move |window, gpui, cx| {
                if window.editor().editing(Form::Companion, &target) {
                    window.editor().close_form();
                } else {
                    window.editor().delete_armed = None;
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
fn delete_button(companion: &w::Companion, armed: bool, cx: &Context<Window>) -> AnyElement {
    let id = companion.id.clone();
    let revision = companion.revision;
    widgets::action_button(
        format!("companion-remove-{id}"),
        if armed { "削除を実行" } else { "削除" },
        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
        cx,
        {
            let id = id.clone();
            move |window, _, cx| {
                if window.editor().delete_armed.as_deref() == Some(id.as_str()) {
                    window.editor().delete_armed = None;
                    window.apply_settings(
                        Action::DeleteCompanion(w::DeleteRequest {
                            id: id.clone(),
                            mutation: mutation(revision),
                            ..Default::default()
                        }),
                        cx,
                    );
                } else {
                    window.editor().delete_armed = Some(id.clone());
                    cx.notify();
                }
            }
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

fn preview_box(settings: &Settings, theme: &Theme) -> Option<AnyElement> {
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
