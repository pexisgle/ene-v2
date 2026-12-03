//! The provider editor: kind tabs, categorized presets and only the fields the
//! chosen kind uses.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Field index of the connection name.
pub(super) const NAME: usize = 0;
pub(super) const ENDPOINT: usize = 1;
pub(super) const COMMAND: usize = 2;
pub(super) const ARGS: usize = 3;
pub(super) const PLUGIN_ID: usize = 4;
pub(super) const ENTRYPOINT: usize = 5;
pub(super) const CREDENTIAL_ENV: usize = 6;
pub(super) const TOOLS: usize = 7;
pub(super) const ADAPTER: usize = 8;
pub(super) const OPTIONS_JSON: usize = 9;
pub(super) const CWD: usize = 10;
pub(super) const ENV: usize = 11;
pub(super) const SECRET_ENV: usize = 12;
pub(super) const AUTH_HEADER: usize = 13;
pub(super) const HEADERS: usize = 14;
/// The two explicit Google Agent Platform inputs.
pub(super) const SCHEMA_PROJECT: usize = 15;
pub(super) const SCHEMA_LOCATION: usize = 16;

/// Provider kinds the editor offers as tabs.
const KINDS: [(w::ProviderKind, &str); 7] = [
    (w::ProviderKind::OpenaiCompatible, "OpenAI 互換"),
    (w::ProviderKind::Native, "専用 API"),
    (w::ProviderKind::Voicevox, "VOICEVOX"),
    (w::ProviderKind::Search, "Web 検索"),
    (w::ProviderKind::McpHttp, "MCP HTTP"),
    (w::ProviderKind::McpStdio, "MCP stdio"),
    (w::ProviderKind::Plugin, "プラグイン"),
];

/// The provider editor's field specs, in the order `save` reads them.
pub(super) fn specs(connection: &w::Connection) -> Vec<FieldSpec> {
    let mut env: Vec<String> = connection
        .env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    env.sort();
    let mut headers: Vec<String> = connection
        .headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect();
    headers.sort();
    let mut specs = vec![
        FieldSpec::line("名前", connection.name.clone()),
        FieldSpec::line("URL", connection.endpoint.clone()),
        FieldSpec::line("コマンド", connection.command.clone()),
        FieldSpec::multi("引数（1行に1つ）", connection.args.join("\n"), 3),
        FieldSpec::line("プラグイン ID", connection.plugin_id.clone()),
        FieldSpec::line("エントリーポイント", connection.entrypoint.clone()),
        FieldSpec::line(
            "認証用環境変数",
            connection.credential_env.clone().unwrap_or_default(),
        ),
        FieldSpec::line(
            "許可するツール名（カンマ区切り）",
            connection.mcp_tools.names.join(", "),
        ),
        FieldSpec::line("アダプター ID", connection.adapter.clone()),
        FieldSpec::multi("詳細設定（JSON）", connection.options_json.clone(), 2),
        FieldSpec::line("作業ディレクトリ（cwd）", connection.cwd.clone()),
        FieldSpec::multi("環境変数（KEY=VALUE を改行区切り）", env.join("\n"), 3),
        FieldSpec::line(
            "秘密情報を渡す環境変数名（secret_env_var）",
            connection.secret_env_var.clone(),
        ),
        FieldSpec::line(
            "認証ヘッダー名（空欄時は Bearer）",
            connection.auth_header.clone(),
        ),
        FieldSpec::multi(
            "カスタムヘッダー（Name: Value を改行区切り）",
            headers.join("\n"),
            3,
        ),
    ];
    specs.extend(schema_options::specs(&connection.options_json));
    specs
}

/// The adapter the open form currently names.
pub(super) fn adapter(settings: &Settings, cx: &App) -> String {
    settings
        .fields
        .get(ADAPTER)
        .map_or_else(String::new, |(_, field)| field.text(cx))
}

pub(super) fn new_form(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .v_flex()
        .gap(px(16.))
        .child(widgets::section_heading("プロバイダーを追加", None, theme))
        .child(render(settings, cx))
        .into_any_element()
}

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let advanced = settings.provider_advanced;
    let kind = settings.provider;
    let stdio = kind == w::ProviderKind::McpStdio;
    let google = schema_options::is_agent_platform(&adapter(settings, cx));
    let fields = |indices: &[usize]| {
        indices
            .iter()
            .map(|&i| forms::plain_field(settings, i))
            .collect::<Vec<_>>()
    };
    let extra: &[usize] = match kind {
        w::ProviderKind::McpStdio => &[CWD, ENV, SECRET_ENV],
        w::ProviderKind::McpHttp => &[CREDENTIAL_ENV, AUTH_HEADER, HEADERS],
        w::ProviderKind::Plugin => &[CREDENTIAL_ENV],
        _ => &[ADAPTER, CREDENTIAL_ENV],
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(12.))
        .when(
            !is_mcp(Some(kind)) && kind != w::ProviderKind::Search,
            |body| body.child(preset_picker(settings, &theme, cx)),
        )
        .child(forms::plain_field(settings, NAME))
        .when(!stdio, |body| {
            body.child(forms::plain_field(settings, ENDPOINT))
        })
        .when(stdio, |body| body.children(fields(&[COMMAND, ARGS])))
        .when(kind == w::ProviderKind::Plugin, |body| {
            body.children(fields(&[PLUGIN_ID, ENTRYPOINT]))
        })
        .when(google, |body| {
            body.child(schema_options::render(settings, &theme, cx))
        })
        .when(is_mcp(Some(kind)), |body| {
            body.child(mcp_scope(settings, &theme, cx))
        })
        .child(div().h_flex().child(widgets::disclosure_row(
            "provider-details",
            "詳細設定",
            advanced,
            &theme,
            widgets::deferred(cx, |window, _, cx| {
                let settings = window.editor();
                settings.provider_advanced = !settings.provider_advanced;
                cx.notify();
            }),
        )))
        .when(advanced, |body| {
            body.child(
                div()
                    .v_flex()
                    .gap(px(10.))
                    .bg(theme.bg_blush)
                    .rounded(px(10.))
                    .p(px(12.))
                    .child(kind_picker(settings, &theme, cx))
                    .child(enabled_row(settings, &theme, cx))
                    .children(fields(extra))
                    .when(!google, |body| {
                        body.child(forms::plain_field(settings, OPTIONS_JSON))
                    }),
            )
        })
        .child(forms::footer(settings, Form::Provider, cx))
        .into_any_element()
}

fn kind_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let current = settings.provider;
    let select = widgets::deferred_value(cx, |window, value: &String, _, cx| {
        if let Some((kind, _)) = KINDS.iter().find(|(_, label)| *label == value) {
            window.editor().provider = *kind;
            cx.notify();
        }
    });
    widgets::labeled_field(
        "接続方式",
        Picker {
            id: "provider-kind",
            selected: KINDS
                .iter()
                .find(|(k, _)| *k == current)
                .map_or("", |(_, label)| *label)
                .to_owned(),
            choices: KINDS
                .iter()
                .filter(|(kind, _)| {
                    is_mcp(Some(*kind)) == is_mcp(Some(current))
                        && (*kind == w::ProviderKind::Search)
                            == (current == w::ProviderKind::Search)
                })
                .map(|(_, label)| Choice::plain((*label).to_owned()))
                .collect(),
            placeholder: "方式を選択",
            on_select: select,
        },
        theme,
    )
}

fn enabled_row(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("この接続を有効にする"),
        )
        .child(crate::ui::widgets::toggle_switch(
            "provider-enabled",
            settings.connection.enabled,
            true,
            theme,
            widgets::deferred(cx, |window, _, cx| {
                let enabled = window.editor().connection.enabled;
                window.editor().connection.enabled = !enabled;
                cx.notify();
            }),
        ))
        .into_any_element()
}

fn preset_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let choices = settings
        .presets
        .iter()
        .filter(|preset| !preset.roles.is_empty())
        .map(|preset| {
            let purpose = ROLES
                .iter()
                .find(|(role, _)| preset.roles.contains(&(*role).into()))
                .map(|(_, label)| (*label).to_owned());
            Choice {
                value: preset.label.clone(),
                label: preset.label.clone(),
                detail: purpose,
            }
        })
        .collect();
    let name = settings.fields[NAME].1.text(cx);
    let current_adapter = adapter(settings, cx);
    let selected = settings
        .presets
        .iter()
        .find(|p| p.label == name && p.kind == settings.provider && p.adapter == current_adapter)
        .map_or_else(String::new, |p| p.label.clone());
    let select = widgets::deferred_value(cx, |window, label: &String, gpui, cx| {
        let settings = window.editor();
        let Some(preset) = settings.presets.iter().find(|p| p.label == *label).cloned() else {
            return;
        };
        let Some(kind) = preset.kind.as_known() else {
            return;
        };
        let google = schema_options::is_agent_platform(&preset.adapter);
        let keep_options = google && schema_options::is_agent_platform(&adapter(settings, cx));
        settings.provider = kind;
        settings.set_field_value(NAME, preset.label, gpui, cx);
        settings.set_field_value(ENDPOINT, preset.endpoint, gpui, cx);
        settings.set_field_value(ADAPTER, preset.adapter, gpui, cx);
        settings.set_field_value(PLUGIN_ID, preset.plugin_id, gpui, cx);
        settings.set_field_value(ENTRYPOINT, preset.entrypoint, gpui, cx);
        if !keep_options {
            settings.schema_raw = false;
            settings.set_field_value(OPTIONS_JSON, preset.options_json.clone(), gpui, cx);
            if google {
                let options =
                    schema_options::Options::parse(&preset.options_json).unwrap_or_default();
                settings.set_field_value(SCHEMA_PROJECT, options.project_id, gpui, cx);
                settings.set_field_value(SCHEMA_LOCATION, options.location, gpui, cx);
            }
        }
        settings.form_error = None;
        cx.notify();
    });
    widgets::labeled_field(
        "サービス",
        Picker {
            id: "provider-preset",
            placeholder: "サービスを選ぶか、下の欄に直接入力",
            selected,
            choices,
            on_select: select,
        },
        theme,
    )
}

/// The MCP scope switch and the tool list fetch.
fn mcp_scope(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let id = settings.connection.id.clone();
    let has_connection = !id.is_empty();
    div()
        .w_full()
        .v_flex()
        .gap(px(8.))
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child("すべての MCP ツールを公開する"),
                )
                .child(crate::ui::widgets::toggle_switch(
                    "mcp-scope",
                    settings.all_mcp_tools,
                    true,
                    theme,
                    widgets::deferred(cx, |window, _, cx| {
                        let all = window.editor().all_mcp_tools;
                        window.editor().all_mcp_tools = !all;
                        cx.notify();
                    }),
                )),
        )
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(widgets::action_button(
                    "mcp-fetch-tools",
                    "MCP ツールを取得",
                    ButtonStyle::new(Tone::Ghost)
                        .icon(Icon::RefreshCw)
                        .enabled(has_connection),
                    cx,
                    move |window, _, cx| {
                        window.apply_settings(Action::McpTools(id.clone()), cx);
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(if has_connection {
                            "保存済みの接続から一覧を取得します。"
                        } else {
                            "先に接続を保存すると取得できます。"
                        }),
                ),
        )
        .when(!settings.all_mcp_tools, |this| {
            this.child(forms::plain_field(settings, TOOLS))
        })
        .when(
            !settings.all_mcp_tools && !settings.mcp_tools.is_empty(),
            |this| this.child(tool_checklist(settings, theme, cx)),
        )
        .into_any_element()
}

/// The checkbox-style toggles for selecting tools from a fetched MCP list.
fn tool_checklist(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let selection = settings
        .fields
        .get(TOOLS)
        .map_or_else(String::new, |(_, field)| field.text(cx));
    let selected: std::collections::HashSet<_> = selection.split(',').map(str::trim).collect();
    let rows = settings.mcp_tools.iter().map(|tool| {
        let id = tool.clone();
        widgets::checkbox(
            format!("mcp-tool-{tool}"),
            tool.clone(),
            selected.contains(tool.as_str()),
            widgets::deferred(cx, move |window, gpui, cx| {
                let Some((_, field)) = window.editor().fields.get(TOOLS) else {
                    return;
                };
                let current = field.text(cx);
                let mut list: Vec<String> = current
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect();
                if let Some(position) = list.iter().position(|item| item == &id) {
                    list.remove(position);
                } else {
                    list.push(id.clone());
                }
                window
                    .editor()
                    .set_field_value(TOOLS, list.join(", "), gpui, cx);
                cx.notify();
            }),
        )
    });
    div()
        .w_full()
        .v_flex()
        .gap(px(6.))
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink_muted)
                .child(format!(
                    "公開する MCP ツール（候補 {} 件）",
                    settings.mcp_tools.len()
                )),
        )
        .child(widgets::checklist("mcp-tools").children(rows))
        .into_any_element()
}
