//! `コンパニオン`: the companions and the characters they copy from.
//!
//! A character is a registered material: any of a mind, an avatar and a voice.
//! A companion owns its own copies of those, its models and its residency.
//! Every editor expands inline under its own row, and new items open where the
//! `+` was pressed.

use super::{companion_form, *};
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
        "一緒に過ごすコンパニオンの性格・姿・声を設定します。キャラクターは、コンパニオンに写せる素材です。",
        &theme,
    );
    let import_open = settings.creating(Form::Package);
    let companions = snapshot
        .companions
        .iter()
        .map(|companion| companion_row(settings, snapshot, companion, active, &theme, cx));
    let characters = snapshot
        .characters
        .iter()
        .map(|character| characters::row(character, &theme, cx));
    div()
        .w_full()
        .v_flex()
        .gap(px(16.))
        .child(header)
        .child(widgets::section_heading(
            "コンパニオン",
            Some(add_companion(settings, cx)),
            &theme,
        ))
        .when(settings.creating(Form::Companion), |body| {
            body.child(widgets::card(&theme).p(px(16.)).child(companion_form::render(
                settings, snapshot, cx,
            )))
        })
        .child(
            div()
                .w_full()
                .v_flex()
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
            Some(import_button(settings, cx)),
            &theme,
        ))
        .children(import_open.then(|| forms::form_body(settings, Form::Package, cx)))
        .child(
            div()
                .w_full()
                .v_flex()
                .gap(px(10.))
                .when(snapshot.characters.is_empty(), |list| {
                    list.child(widgets::card(&theme).child(empty_line(
                        "キャラクターがいません。パッケージを読み込むか、コンパニオンを書き出して追加できます。",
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

fn import_button(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let importing = settings.creating(Form::Package);
    widgets::action_button(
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
                let specs = [FieldSpec::line("パッケージファイルパス", String::new())];
                window
                    .editor()
                    .open(Form::Package, String::new(), specs, gpui, cx);
            }
            cx.notify();
        },
    )
}

fn add_companion(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let open = settings.creating(Form::Companion);
    widgets::action_button(
        "add-companion",
        if open {
            "閉じる"
        } else {
            "コンパニオンを追加"
        },
        ButtonStyle::new(if open { Tone::Ghost } else { Tone::Primary }).icon(if open {
            Icon::Close
        } else {
            Icon::Plus
        }),
        cx,
        move |window, gpui, cx| {
            if open {
                window.editor().close_form();
            } else {
                companion_form::open_new(window, gpui, cx);
            }
            cx.notify();
        },
    )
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
        .child(identity(companion, active, theme))
        .child(controls(settings, companion, resident, theme, cx));
    let editor = settings
        .editing(Form::Companion, &id)
        .then(|| companion_form::render(settings, snapshot, cx));
    widgets::card(theme)
        .child(row)
        .children(editor.map(|editor| widgets::expansion_fence(theme, editor)))
        .when(settings.editing(Form::Package, &id), |card| {
            card.child(widgets::expansion_fence(
                theme,
                forms::form_body(settings, Form::Package, cx),
            ))
        })
        .into_any_element()
}

/// The left column: the name with its `対話中` pill and the persona. The pill
/// says the pod is talking with this companion, not that its avatar is drawn:
/// a companion that is not resident has no body on this screen.
fn identity(companion: &w::Companion, active: &str, theme: &Theme) -> AnyElement {
    let is_current = companion.id == active;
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
                    line.child(StatusTone::Ok.pill("対話中", theme))
                }),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .truncate()
                .child(companion.profile.persona.clone()),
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
                export_button(companion, cx),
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
                    companion_form::open(window, draft.clone(), gpui, cx);
                }
                cx.notify();
            }
        },
    )
}

/// Opens the package form that writes this companion out as a character.
fn export_button(companion: &w::Companion, cx: &Context<Window>) -> action_menu::Command {
    let id = companion.id.clone();
    action_menu::Command::new(
        "書き出し",
        Icon::Download,
        cx,
        move |window, gpui, cx| {
            let settings = window.editor();
            settings.export_profile = true;
            settings.export_avatar = true;
            settings.export_voice = true;
            let specs = [FieldSpec::line("保存先ファイルパス", String::new())];
            settings.open(Form::Package, id.clone(), specs, gpui, cx);
            cx.notify();
        },
    )
}

/// Deletes the companion, arming first and executing on the second press.
fn delete_button(companion: &w::Companion, cx: &Context<Window>) -> action_menu::Command {
    let id = companion.id.clone();
    let name = companion.name.clone();
    action_menu::Command::new(
        "コンパニオンを削除",
        Icon::Trash,
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("コンパニオンを削除しますか？", name.clone()),
                Action::DeleteCompanion(w::Id {
                    id: id.clone(),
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
