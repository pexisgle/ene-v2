//! One connection row: its badges and the pills that act on it.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// One connection card with probe/credential badges and its inline editors.
pub(super) fn row(
    settings: &Settings,
    connection: &w::Connection,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = connection.id.clone();
    let editing = settings.editing(Form::Provider, &id);
    let keying = settings.editing(Form::Credential, &id);
    let description = row_description(connection);
    let row = div()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink)
                                .truncate()
                                .child(connection.name.clone()),
                        )
                        .child(probe_pill(settings, &id, theme))
                        .child(credential_pill(connection, theme)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .truncate()
                        .child(description),
                ),
        )
        .child(row_actions(settings, connection, editing, cx));
    let editor = editing.then(|| forms::form_body(settings, cx));
    let key_editor = keying.then(|| credentials::render(settings, cx));
    widgets::card(theme)
        .child(row)
        .children(
            editor
                .or(key_editor)
                .map(|editor| widgets::expansion_fence(theme, editor)),
        )
        .into_any_element()
}

fn row_description(connection: &w::Connection) -> String {
    match connection.kind.as_known() {
        Some(w::ProviderKind::McpStdio) => {
            if connection.args.is_empty() {
                connection.command.clone()
            } else {
                format!("{} {}", connection.command, connection.args.join(" "))
            }
        }
        _ => connection.endpoint.clone(),
    }
}

fn row_actions(
    settings: &Settings,
    connection: &w::Connection,
    editing: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let id = connection.id.clone();
    let voice = connection.kind == w::ProviderKind::Voicevox;
    div()
        .flex_none()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.))
        .child(toggle_cell(connection, cx))
        .child(probe_cell(&id, cx))
        .child(models_cell(&id, voice, cx))
        .child(key_cell(settings, connection, cx))
        .when(connection.credential_configured, |row| {
            row.child(revoke_cell(settings, connection, cx))
        })
        .child(edit_cell(connection, editing, cx))
        .child(delete_cell(connection, cx))
        .into_any_element()
}

fn toggle_cell(connection: &w::Connection, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let mut toggled = connection.clone();
    toggled.enabled = !connection.enabled;
    let revision = connection.revision;
    crate::ui::widgets::toggle_switch(
        format!("{id}-enabled"),
        connection.enabled,
        true,
        &Theme::strawberry_milk(),
        widgets::deferred(cx, move |window, _, cx| {
            window.apply_settings(
                Action::PutConnection(w::ConnectionChange {
                    mutation: mutation(revision),
                    connection: Some(toggled.clone()).into(),
                    ..Default::default()
                }),
                cx,
            );
        }),
    )
}

fn probe_cell(id: &str, cx: &Context<Window>) -> AnyElement {
    let target = id.to_owned();
    widgets::action_button(
        format!("{id}-probe"),
        "確認",
        ButtonStyle::new(Tone::Ghost).icon(Icon::Gauge),
        cx,
        move |window, _, cx| {
            window.apply_settings(
                Action::Probe(w::ProbeRequest {
                    connection_id: target.clone(),
                    ..Default::default()
                }),
                cx,
            );
        },
    )
}

fn models_cell(id: &str, voice: bool, cx: &Context<Window>) -> AnyElement {
    let target = id.to_owned();
    widgets::action_button(
        format!("{id}-fetch"),
        if voice {
            "話者一覧"
        } else {
            "モデル一覧"
        },
        ButtonStyle::new(Tone::Ghost).icon(Icon::Refresh),
        cx,
        move |window, _, cx| {
            window.apply_settings(Action::Models(target.clone()), cx);
        },
    )
}

fn key_cell(settings: &Settings, connection: &w::Connection, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let keying = settings.editing(Form::Credential, &id);
    let draft = connection.clone();
    widgets::action_button(
        format!("{id}-key"),
        if keying {
            "閉じる"
        } else if connection.credential_configured {
            "キー変更"
        } else {
            "キー登録"
        },
        ButtonStyle::new(if keying { Tone::Soft } else { Tone::Ghost }).icon(Icon::Lock),
        cx,
        move |window, gpui, cx| {
            if window.editor().editing(Form::Credential, &id) {
                window.editor().close_form();
                cx.notify();
                return;
            }
            let specs = [FieldSpec::masked("API キー", String::new())];
            let settings = window.editor();
            settings.connection = draft.clone();
            settings.credential_bulk = false;
            settings.open(Form::Credential, id.clone(), specs, gpui, cx);
            cx.notify();
        },
    )
}

fn revoke_cell(
    settings: &Settings,
    connection: &w::Connection,
    cx: &Context<Window>,
) -> AnyElement {
    let id = connection.id.clone();
    let armed = settings.credential_armed.as_deref() == Some(id.as_str());
    let revision = connection.revision;
    widgets::action_button(
        format!("{id}-revoke"),
        if armed {
            "本当に削除"
        } else {
            "キー削除"
        },
        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
        cx,
        move |window, _, cx| {
            if window.editor().credential_armed.as_deref() == Some(id.as_str()) {
                window.editor().credential_armed = None;
                window.apply_settings(
                    Action::Credential(w::CredentialChange {
                        mutation: mutation(revision),
                        connection_id: id.clone(),
                        secret: None,
                        ..Default::default()
                    }),
                    cx,
                );
            } else {
                window.editor().credential_armed = Some(id.clone());
                cx.notify();
            }
        },
    )
}

fn edit_cell(connection: &w::Connection, editing: bool, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let draft = connection.clone();
    widgets::action_button(
        format!("{id}-edit"),
        if editing { "閉じる" } else { "編集" },
        ButtonStyle::new(if editing { Tone::Soft } else { Tone::Ghost }).icon(Icon::Sliders),
        cx,
        move |window, gpui, cx| {
            if window.editor().editing(Form::Provider, &id) {
                window.editor().close_form();
                cx.notify();
                return;
            }
            let specs = provider_form::specs(&draft);
            let settings = window.editor();
            settings.connection = draft.clone();
            settings.provider = draft
                .kind
                .as_known()
                .filter(|kind| *kind != w::ProviderKind::Unspecified)
                .unwrap_or(w::ProviderKind::OpenaiCompatible);
            settings.all_mcp_tools = draft.mcp_tools.all;
            settings.schema_raw = schema_options::is_agent_platform(&draft.adapter)
                && schema_options::Options::parse(&draft.options_json).is_none();
            settings.open(Form::Provider, id.clone(), specs, gpui, cx);
            cx.notify();
        },
    )
}

fn delete_cell(connection: &w::Connection, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let name = connection.name.clone();
    let revision = connection.revision;
    widgets::action_button(
        format!("{id}-delete"),
        "削除",
        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
        cx,
        move |window, gpui, cx| {
            let title = format!("接続先「{name}」を削除しますか？");
            window.confirm_action(
                (
                    &title,
                    Some("保存済みの認証情報も同時に削除されます。"),
                    "削除",
                ),
                Action::DeleteConnection(w::DeleteRequest {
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

/// The probe outcome of one connection as an explicit state word.
fn probe_pill(settings: &Settings, id: &str, theme: &Theme) -> AnyElement {
    match settings.probe_result(id) {
        Some(w::probe_result::Status::Ok) => crate::ui::widgets::status_pill(
            "接続先を確認済み",
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        ),
        Some(_) => crate::ui::widgets::status_pill(
            "接続エラー",
            Some(theme.danger),
            theme.danger_soft,
            theme.danger_fg,
        ),
        None => crate::ui::widgets::status_pill(
            "未確認",
            Some(theme.ink_placeholder),
            theme.bg_blush,
            theme.ink_muted,
        ),
    }
}

fn credential_pill(connection: &w::Connection, theme: &Theme) -> AnyElement {
    if connection.credential_configured {
        crate::ui::widgets::status_pill("登録済み", None, theme.mint_soft, theme.mint_fg)
    } else if connection
        .credential_env
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
    {
        crate::ui::widgets::status_pill("環境変数", None, theme.accent_soft, theme.accent_soft_fg)
    } else {
        crate::ui::widgets::status_pill("未登録", None, theme.bg_blush, theme.ink_muted)
    }
}
