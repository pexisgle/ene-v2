//! The non-character editor bodies: provider, credential, role, rule, policy,
//! plugin and character-package forms.
//!
//! Every body is drawn inside the hairline fence of the row it belongs to; the
//! caller decides where that is, this module only knows what the fields are.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Draws the open form's body, whatever kind it is.
pub(super) fn form_body(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    match settings.form {
        Some(Form::Provider) => provider_form::render(settings, cx),
        Some(Form::Role) => role_editor::render(settings, &settings.companion, cx),
        Some(Form::Credential) => credentials::render(settings, cx),
        Some(Form::Character) => div()
            .text_xs()
            .text_color(Theme::strawberry_milk().ink_muted)
            .child("キャラクターは一覧から編集してください。")
            .into_any_element(),
        Some(form) => simple_form(settings, form, cx),
        None => div().into_any_element(),
    }
}

/// Fields plus extras plus the confirm/close footer.
fn simple_form(settings: &Settings, form: Form, cx: &Context<Window>) -> AnyElement {
    let fields: Vec<AnyElement> = (0..settings.fields.len())
        .map(|index| plain_field(settings, index))
        .collect();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(extras(settings, form, cx))
        .children(fields)
        .child(footer(form, cx))
        .into_any_element()
}

/// One labelled field of the open form, by its spec index.
pub(super) fn plain_field(settings: &Settings, index: usize) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let Some((label, input)) = settings.fields.get(index) else {
        return div().into_any_element();
    };
    widgets::labeled_field(label, input.render(), &theme)
}

/// Whatever the form kind needs besides its plain fields.
fn extras(settings: &Settings, form: Form, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let block = div().w_full().flex().flex_col().gap(px(8.));
    match form {
        Form::Policy => {
            let on = settings.full_access;
            block
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.ink_muted)
                                .child("FullAccess（高リスクも自動許可）"),
                        )
                        .child(crate::ui::widgets::toggle_switch(
                            "full-access",
                            on,
                            true,
                            &theme,
                            widgets::deferred(cx, move |window, _, cx| {
                                window.editor().full_access = !on;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element()
        }
        Form::Rule => {
            let on = settings.rule_allow;
            block
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.ink_muted)
                                .child("許可（Allow）"),
                        )
                        .child(crate::ui::widgets::toggle_switch(
                            "rule-allow",
                            on,
                            true,
                            &theme,
                            widgets::deferred(cx, move |window, _, cx| {
                                window.editor().rule_allow = !on;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element()
        }
        Form::Package if !settings.character.id.is_empty() => export_scope(settings, cx),
        Form::Plugin | Form::ClientPlugin => block.child(pick_folder(cx)).into_any_element(),
        Form::Package => block.child(pick_file(cx)).into_any_element(),
        _ => block.into_any_element(),
    }
}

fn pick_folder(cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        "pick-plugin-dir",
        "フォルダーを選ぶ",
        ButtonStyle::new(Tone::Ghost).icon(Icon::Folder),
        cx,
        |window, gpui, cx| {
            window.pick_path_for_field(
                0,
                gpui::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("プラグインのフォルダーを選ぶ".into()),
                },
                gpui,
                cx,
            );
        },
    )
}

fn pick_file(cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        "pick-import-file",
        "ファイルを選ぶ",
        ButtonStyle::new(Tone::Ghost).icon(Icon::Folder),
        cx,
        |window, gpui, cx| {
            window.pick_path_for_field(
                0,
                gpui::PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("パッケージファイルを選ぶ".into()),
                },
                gpui,
                cx,
            );
        },
    )
}

/// The switches that decide what a character package contains.
fn export_scope(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let items = [
        ("心（プロフィール）", settings.export_profile, "exp-profile"),
        ("姿（アバター）", settings.export_avatar, "exp-avatar"),
        ("声（音声設定）", settings.export_voice, "exp-voice"),
    ];
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink_muted)
                .child("含める要素（ライセンスに注意）"),
        )
        .children(items.map(|(label, on, id)| {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(div().text_xs().text_color(theme.ink).child(label))
                .child(crate::ui::widgets::toggle_switch(
                    id,
                    on,
                    true,
                    &theme,
                    widgets::deferred(cx, move |window, _, cx| {
                        let settings = window.editor();
                        match id {
                            "exp-profile" => settings.export_profile = !on,
                            "exp-avatar" => settings.export_avatar = !on,
                            _ => settings.export_voice = !on,
                        }
                        cx.notify();
                    }),
                ))
        }))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("アバターと声は配布元のライセンスに従ってください。"),
        )
        .into_any_element()
}

/// Confirm and close buttons for a form body.
pub(super) fn footer(form: Form, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .justify_end()
        .gap(px(8.))
        .child(widgets::action_button(
            "form-cancel",
            "閉じる",
            ButtonStyle::new(Tone::Ghost),
            cx,
            |window, _, cx| {
                window.editor().close_form();
                cx.notify();
            },
        ))
        .child(widgets::action_button(
            "form-save",
            "確定",
            ButtonStyle::new(Tone::Primary).icon(Icon::Check),
            cx,
            move |window, _, cx| {
                for action in save::save_form(window.editor(), form, cx) {
                    window.apply_settings(action, cx);
                }
            },
        ))
        .into_any_element()
}
