//! The non-character editor bodies: provider, credential, role, rule, policy,
//! plugin and character-package forms.
//!
//! Every body is drawn inside the hairline fence of the row it belongs to; the
//! caller decides where that is, this module only knows what the fields are.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Field index of the companion editor's avatar override.
///
/// Companions render most of their fields plainly, so only the two that carry a
/// custom control are named; both follow the order `companions::companion_fields`
/// emits.
const COMPANION_AVATAR: usize = 1;
/// Field index of the companion editor's voice override.
const COMPANION_SPEAKER: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    Personality,
    Avatar,
    Voice,
}

impl Detail {
    pub(super) fn section(
        self,
        settings: &Settings,
        cx: &Context<Window>,
        fields: impl IntoIterator<Item = AnyElement>,
    ) -> impl IntoElement {
        let label = match self {
            Self::Personality => "性格・会話例・背景",
            Self::Avatar if settings.open_form() == Some(Form::Character) => "アバター",
            Self::Avatar => "アバターと配置",
            Self::Voice => "声と読み上げ",
        };
        let open = settings.panels.detail == Some(self);
        let theme = Theme::strawberry_milk();
        div()
            .w_full()
            .v_flex()
            .gap(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(div().h_flex().child(widgets::disclosure_row(
                label,
                label,
                open,
                &theme,
                widgets::deferred(cx, move |window, _, cx| {
                    window.editor().panels.detail = (!open).then_some(self);
                    cx.notify();
                }),
            )))
            .when(open, |body| body.children(fields))
    }
}

/// Draws the open form's body, whatever kind it is.
pub(super) fn form_body(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    match settings.open_form() {
        Some(Form::Provider) => provider_form::render(settings, cx),
        Some(Form::Role) => role_editor::render(settings, cx),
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
    let field = |index| match (form, index) {
        (Form::Companion, COMPANION_AVATAR) => {
            character_form::avatar_field(settings, index, "", cx)
        }
        (Form::Companion, COMPANION_SPEAKER) => {
            character_form::voice_field(settings, index, true, cx)
        }
        _ => plain_field(settings, index),
    };
    let editing_companion = form == Form::Companion && !settings.creating(form);
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .child(extras(settings, form, cx))
        .when(editing_companion, |body| {
            body.child(field(0))
                .child(Detail::Avatar.section(
                    settings,
                    cx,
                    (COMPANION_AVATAR..COMPANION_SPEAKER).map(field),
                ))
                .child(Detail::Voice.section(
                    settings,
                    cx,
                    (COMPANION_SPEAKER..settings.fields.len()).map(field),
                ))
        })
        .when(!editing_companion, |body| {
            body.children((0..settings.fields.len()).map(field))
        })
        .child(footer(settings, form, cx))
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
    let block = div().w_full().v_flex().gap(px(8.));
    match form {
        Form::Rule => {
            let on = settings.rule_allow;
            block
                .child(widgets::row_frame(
                    true,
                    "許可（Allow）",
                    None,
                    crate::ui::widgets::toggle_switch(
                        "rule-allow",
                        on,
                        true,
                        &theme,
                        widgets::deferred(cx, move |window, _, cx| {
                            window.editor().rule_allow = !on;
                            cx.notify();
                        }),
                    ),
                    &theme,
                ))
                .into_any_element()
        }
        Form::Package if !settings.character.id.is_empty() => export_scope(settings, cx),
        Form::Plugin | Form::ClientPlugin => block.child(pick_path(true, cx)).into_any_element(),
        Form::Package => block.child(pick_path(false, cx)).into_any_element(),
        _ => block.into_any_element(),
    }
}

fn pick_path(directory: bool, cx: &Context<Window>) -> AnyElement {
    let (id, label, prompt) = if directory {
        (
            "pick-plugin-dir",
            "フォルダーを選ぶ",
            "プラグインのフォルダーを選ぶ",
        )
    } else {
        (
            "pick-import-file",
            "ファイルを選ぶ",
            "パッケージファイルを選ぶ",
        )
    };
    widgets::action_button(
        id,
        label,
        ButtonStyle::new(Tone::Ghost).icon(Icon::Folder),
        cx,
        move |window, gpui, cx| {
            window.pick_path_for_field(
                0,
                gpui::PathPromptOptions {
                    files: !directory,
                    directories: directory,
                    multiple: false,
                    prompt: Some(prompt.into()),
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
        .v_flex()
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
                .h_flex()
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
pub(super) fn footer(settings: &Settings, form: Form, cx: &Context<Window>) -> AnyElement {
    let buttons = div()
        .w_full()
        .flex()
        .flex_row()
        .justify_end()
        .gap(px(8.))
        .child(widgets::action_button(
            "form-cancel",
            "キャンセル",
            ButtonStyle::new(Tone::Ghost),
            cx,
            |window, _, cx| {
                window.editor().close_form();
                cx.notify();
            },
        ))
        .child(widgets::action_button(
            "form-save",
            "保存",
            ButtonStyle::new(Tone::Primary).icon(Icon::Check),
            cx,
            move |window, _, cx| {
                if let Some(action) = save::save_form(window.editor(), form, cx) {
                    match action {
                        Action::PutConnection(query) => window.save_connection_draft(query, cx),
                        action => window.apply_settings(action, cx),
                    }
                }
                cx.notify();
            },
        ));
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .when_some(settings.form_error, |body, message| {
            body.child(widgets::field_error(message))
        })
        .child(buttons)
        .into_any_element()
}
