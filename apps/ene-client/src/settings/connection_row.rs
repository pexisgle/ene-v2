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
    let open = settings.expanded_connection.as_deref() == Some(id.as_str());
    let target = id.clone();
    let summary = div()
        .w_full()
        .h_flex()
        .px(px(16.))
        .py(px(12.))
        .gap(px(10.))
        .child(
            div()
                .v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(connection.name.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(description),
                ),
        )
        .child(if connection.enabled {
            probe_pill(settings, connection, theme)
        } else {
            crate::ui::widgets::StatusTone::Neutral.pill("無効", theme)
        })
        .child(widgets::disclosure_row(
            format!("details-{id}"),
            "管理",
            open,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                let settings = window.editor();
                settings.close_form();
                settings.expanded_connection = (!open).then(|| target.clone());
                cx.notify();
            }),
        ));
    let editor = editing.then(|| forms::form_body(settings, cx));
    let key_editor = keying.then(|| credentials::render(settings, cx));
    widgets::card(theme)
        .child(summary)
        .when(open, |card| {
            card.child(widgets::row_frame(
                true,
                "接続を有効にする",
                None,
                toggle_cell(connection, cx),
                theme,
            ))
            .child(widgets::row_frame(
                true,
                "API キー",
                Some(credential_pill(connection, theme)),
                div()
                    .h_flex()
                    .gap(px(8.))
                    .child(key_cell(settings, connection, cx))
                    .when(connection.credential_configured, |row| {
                        row.child(revoke_cell(connection, cx))
                    })
                    .into_any_element(),
                theme,
            ))
            .when_some(key_editor, |card, editor| {
                card.child(widgets::expansion_fence(theme, editor))
            })
            .child(
                widgets::inset_section(theme)
                    .child(row_actions(connection, editing, cx))
                    .when_some(
                        settings.models.get(&(
                            id.clone(),
                            if settings.is_voice_connection(&id) {
                                Role::Synthesis
                            } else {
                                Role::Unspecified
                            } as i32,
                        )),
                        |body, models| {
                            let message = if connection.kind == w::ProviderKind::Voicevox
                                || connection.plugin_id == "voicevox"
                            {
                                if models.is_empty() {
                                    "話者が見つかりませんでした。".to_owned()
                                } else {
                                    format!("{} 件の話者を取得しました。", models.len())
                                }
                            } else if models.is_empty() {
                                "候補がありません。モデル ID は「モデル割り当て」で入力できます。"
                                    .to_owned()
                            } else {
                                format!(
                                    "{} 件の候補を取得しました。「モデル割り当て」で選べます。",
                                    models.len()
                                )
                            };
                            body.child(div().text_sm().text_color(theme.ink_muted).child(message))
                        },
                    ),
            )
            .when_some(editor, |card, editor| {
                card.child(widgets::expansion_fence(theme, editor))
            })
        })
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

fn row_actions(connection: &w::Connection, editing: bool, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let voice = connection.kind == w::ProviderKind::Voicevox || connection.plugin_id == "voicevox";
    let offers_models =
        !is_mcp(connection.kind.as_known()) && connection.kind != w::ProviderKind::Search;
    let mut commands = vec![edit_cell(connection, editing, cx)];
    if offers_models {
        commands.push(models_cell(&id, voice, cx));
    }
    commands.push(delete_cell(connection, cx));
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(probe_cell(&id, cx))
        .child(action_menu::menu(
            format!("{id}-actions"),
            format!("{}の操作", connection.name),
            commands,
        ))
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
        "接続を確認",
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

fn models_cell(id: &str, voice: bool, cx: &Context<Window>) -> action_menu::Command {
    let target = id.to_owned();
    action_menu::Command::new(
        if voice {
            "話者一覧を取得"
        } else {
            "モデル一覧を取得"
        },
        Icon::RefreshCw,
        cx,
        move |window, _, cx| {
            window.apply_settings(
                Action::Models(
                    target.clone(),
                    if voice {
                        Role::Synthesis
                    } else {
                        Role::Unspecified
                    },
                ),
                cx,
            );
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
            "キーを変更"
        } else {
            "キーを登録"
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

fn revoke_cell(connection: &w::Connection, cx: &Context<Window>) -> AnyElement {
    let id = connection.id.clone();
    let name = connection.name.clone();
    let revision = connection.revision;
    widgets::action_button(
        format!("{id}-revoke"),
        "キーを削除",
        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("API キーを削除しますか？", name.clone())
                    .detail("次の認証にはキーの再登録が必要です。"),
                Action::Credential(w::CredentialChange {
                    mutation: mutation(revision),
                    connection_id: id.clone(),
                    secret: None,
                    ..Default::default()
                }),
                gpui,
                cx,
            );
        },
    )
}

fn edit_cell(
    connection: &w::Connection,
    editing: bool,
    cx: &Context<Window>,
) -> action_menu::Command {
    let id = connection.id.clone();
    let draft = connection.clone();
    action_menu::Command::new(
        if editing {
            "編集を閉じる"
        } else {
            "接続先を編集"
        },
        Icon::SlidersVertical,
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

fn delete_cell(connection: &w::Connection, cx: &Context<Window>) -> action_menu::Command {
    let id = connection.id.clone();
    let name = connection.name.clone();
    let revision = connection.revision;
    let consequence = if connection.credential_configured {
        "この接続先に保存した API キーも削除します。"
    } else {
        "再び使うには、この接続先を登録し直してください。"
    };
    action_menu::Command::new(
        "接続先を削除",
        Icon::Trash,
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("接続先を削除しますか？", name.clone()).detail(consequence),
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
fn probe_pill(settings: &Settings, connection: &w::Connection, theme: &Theme) -> AnyElement {
    match settings.probe_result(connection) {
        Some(w::probe_result::Status::Ok) => crate::ui::widgets::status_pill(
            "確認済み",
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        ),
        Some(status) => crate::ui::widgets::status_pill(
            match status {
                w::probe_result::Status::Authentication => "認証エラー",
                w::probe_result::Status::Access => "アクセス拒否",
                w::probe_result::Status::Limit => "利用制限",
                w::probe_result::Status::Configuration => "設定エラー",
                _ => "接続エラー",
            },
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
