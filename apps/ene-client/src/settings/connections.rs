//! `接続`: the role table, the web search quick card, the MCP wizard and the
//! provider rows with their inline editors.
//!
//! The eight-role assignment table stays visible so it is obvious which
//! connection serves dialogue, work, perception, embedding, synthesis and
//! transcription.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The chapter body.
pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    companion_id: &str,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let companion = snapshot
        .companions
        .iter()
        .find(|row| row.id == companion_id)
        .cloned();
    let roles = companion
        .as_ref()
        .map(|companion| role_table(settings, companion, &theme, cx));
    let rows: Vec<AnyElement> = settings
        .data
        .connections
        .iter()
        .map(|connection| connection_row::row(settings, connection, &theme, cx))
        .collect();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(header(settings, &theme, cx))
        .child(settings.search.render(settings, cx))
        .children(roles)
        .child(widgets::section_heading(
            "プロバイダー・検索・MCP 接続",
            None,
            &theme,
        ))
        .when(settings.panels.add_mcp, |list| {
            list.child(settings.mcp.render(&theme, cx))
        })
        .when(settings.creating(Form::Provider), |list| {
            list.child(new_provider_card(settings, &theme, cx))
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .when(settings.data.connections.is_empty(), |list| {
                    list.child(
                        widgets::card(&theme).child(
                            div()
                                .px(px(16.))
                                .py(px(18.))
                                .text_xs()
                                .text_color(theme.ink_muted)
                                .child(
                                    "登録されている接続はありません。右上の「接続を追加」から設定できます。",
                                ),
                        ),
                    )
                })
                .children(rows),
        )
}

fn header(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let adding = settings.creating(Form::Provider);
    let wizard = settings.panels.add_mcp;
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(widgets::chapter_header(
            "接続",
            "モデル・音声・検索・MCP の接続先と、用途ごとの割り当てを管理します。",
            theme,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(widgets::action_button(
                    "new-mcp",
                    if wizard {
                        "MCP を閉じる"
                    } else {
                        "MCP を追加"
                    },
                    ButtonStyle::new(if wizard { Tone::Soft } else { Tone::Ghost })
                        .icon(Icon::Plug),
                    cx,
                    move |window, _, cx| {
                        let settings = window.editor();
                        settings.panels.add_mcp = !wizard;
                        settings.mcp.open(mcp_wizard::Mode::Npx);
                        cx.notify();
                    },
                ))
                .child(widgets::action_button(
                    "new-provider",
                    if adding {
                        "追加を閉じる"
                    } else {
                        "接続を追加"
                    },
                    ButtonStyle::new(if adding { Tone::Soft } else { Tone::Primary })
                        .icon(Icon::Plus),
                    cx,
                    move |window, gpui, cx| {
                        if window.editor().creating(Form::Provider) {
                            window.editor().close_form();
                            cx.notify();
                            return;
                        }
                        let connection = w::Connection {
                            enabled: true,
                            ..Default::default()
                        };
                        let specs = provider_form::specs(&connection);
                        let settings = window.editor();
                        settings.connection = connection;
                        settings.provider = w::ProviderKind::OpenaiCompatible;
                        settings.all_mcp_tools = false;
                        settings.open(Form::Provider, String::new(), specs, gpui, cx);
                        cx.notify();
                    },
                )),
        )
        .into_any_element()
}

/// The new-connection editor, drawn above the list it will join.
fn new_provider_card(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    widgets::card(theme)
        .child(
            div()
                .px(px(16.))
                .py(px(12.))
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child("新しい接続"),
        )
        .child(widgets::expansion_fence(
            theme,
            forms::form_body(settings, cx),
        ))
        .into_any_element()
}

/// The eight-role assignment table for the active companion.
fn role_table(
    settings: &Settings,
    companion: &w::Companion,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let rows = ROLES
        .iter()
        .copied()
        .map(|(role, label)| role_row(settings, companion, role, label, theme, cx));
    let editing = settings.editing(Form::Role, &companion.id);
    let editor = editing.then(|| role_editor::render(settings, companion, cx));
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(widgets::section_heading(
            "用途ごとのモデル割り当て",
            Some(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(companion.name.clone())
                    .into_any_element(),
            ),
            theme,
        ))
        .child(
            widgets::card(theme)
                .children(rows)
                .children(editor.map(|editor| widgets::expansion_fence(theme, editor))),
        )
        .into_any_element()
}

/// One assignment row: role icon, who serves it and the edit pill.
fn role_row(
    settings: &Settings,
    companion: &w::Companion,
    role: Role,
    label: &'static str,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let assigned = companion
        .models
        .iter()
        .any(|selection| selection.role == role);
    let summary = role_summary(settings, companion, role);
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .px(px(16.))
        .py(px(9.))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(crate::ui::icons::icon(
                    role_icon(role),
                    14.,
                    if assigned {
                        theme.accent
                    } else {
                        theme.ink_placeholder
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink)
                        .w(px(96.))
                        .child(label),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .truncate()
                .text_color(if assigned { theme.ink } else { theme.ink_muted })
                .child(summary),
        )
        .child(role_pill(settings, companion, role, assigned, cx))
        .into_any_element()
}

fn role_summary(settings: &Settings, companion: &w::Companion, role: Role) -> String {
    let Some(selection) = companion.models.iter().find(|model| model.role == role) else {
        return role_fallback_label(role, companion).to_owned();
    };
    let provider = settings
        .data
        .connections
        .iter()
        .find(|connection| connection.id == selection.connection_id)
        .map_or(selection.connection_id.as_str(), |connection| {
            connection.name.as_str()
        });
    format!("{provider} / {}", selection.model)
}

fn role_fallback_label(role: Role, companion: &w::Companion) -> &'static str {
    let has = |candidate: Role| companion.models.iter().any(|model| model.role == candidate);
    match role {
        Role::Work if has(Role::Dialogue) => "フォールバック: 対話モデル",
        Role::Perception | Role::Reflection if has(Role::Dialogue) => "フォールバック: 対話モデル",
        Role::Policy if has(Role::Work) => "フォールバック: 作業モデル",
        Role::Policy if has(Role::Dialogue) => "フォールバック: 対話モデル",
        _ => "未割り当て",
    }
}

fn role_pill(
    settings: &Settings,
    companion: &w::Companion,
    role: Role,
    assigned: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let open = settings.editing(Form::Role, &companion.id) && settings.role == role;
    let target = companion.clone();
    widgets::action_button(
        format!("role-edit-{role:?}"),
        if open {
            "閉じる"
        } else if assigned {
            "変更"
        } else {
            "割り当て"
        },
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }).icon(role_icon(role)),
        cx,
        move |window, gpui, cx| {
            if window.editor().editing(Form::Role, &target.id) && window.editor().role == role {
                window.editor().close_form();
            } else {
                role_editor::open(window, &target, role, gpui, cx);
            }
            cx.notify();
        },
    )
}

pub(super) fn is_mcp(kind: Option<w::ProviderKind>) -> bool {
    matches!(
        kind,
        Some(w::ProviderKind::McpHttp | w::ProviderKind::McpStdio)
    )
}
