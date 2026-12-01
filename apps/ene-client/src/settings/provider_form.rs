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

/// The preset groups, each with the role it serves.
const GROUPS: &[(&str, Role)] = &[
    ("対話・作業", Role::Dialogue),
    ("音声合成（TTS）", Role::Synthesis),
    ("音声認識（STT）", Role::Transcription),
    ("埋め込み", Role::Embedding),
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

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let kinds = KINDS.iter().map(|(kind, label)| {
        let tone = if settings.provider == *kind {
            Tone::Primary
        } else {
            Tone::Ghost
        };
        widgets::action_button(
            format!("kind-{label}"),
            *label,
            ButtonStyle::new(tone),
            cx,
            move |window, _, cx| {
                window.editor().provider = *kind;
                cx.notify();
            },
        )
    });
    let visible = visible_fields(settings, cx);
    let fields: Vec<AnyElement> = visible
        .into_iter()
        .map(|index| forms::plain_field(settings, index))
        .collect();
    let agent_platform = schema_options::is_agent_platform(&adapter(settings, cx));
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .children(kinds),
        )
        .child(enabled_row(settings, &theme, cx))
        .children(preset_groups(settings, cx))
        .children(fields)
        .when(agent_platform, |this| {
            this.child(schema_options::render(settings, &theme, cx))
        })
        .when(is_mcp(Some(settings.provider)), |this| {
            this.child(mcp_scope(settings, &theme, cx))
        })
        .when_some(settings.form_error, gpui::ParentElement::child)
        .child(forms::footer(Form::Provider, cx))
        .into_any_element()
}

/// The field indices worth showing for the kind the form is on.
fn visible_fields(settings: &Settings, cx: &App) -> Vec<usize> {
    let mut visible = match settings.provider {
        w::ProviderKind::McpStdio => vec![NAME, COMMAND, ARGS, OPTIONS_JSON, CWD, ENV, SECRET_ENV],
        w::ProviderKind::McpHttp => vec![
            NAME,
            ENDPOINT,
            CREDENTIAL_ENV,
            OPTIONS_JSON,
            AUTH_HEADER,
            HEADERS,
        ],
        w::ProviderKind::Plugin => vec![
            NAME,
            ENDPOINT,
            PLUGIN_ID,
            ENTRYPOINT,
            CREDENTIAL_ENV,
            OPTIONS_JSON,
        ],
        w::ProviderKind::Native => vec![NAME, ENDPOINT, CREDENTIAL_ENV, ADAPTER, OPTIONS_JSON],
        _ => vec![NAME, ENDPOINT, CREDENTIAL_ENV, ADAPTER, OPTIONS_JSON],
    };
    // The Google Agent Platform block owns its own JSON editor.
    if schema_options::is_agent_platform(&adapter(settings, cx)) {
        visible.retain(|index| *index != OPTIONS_JSON);
    }
    visible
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

/// The categorized preset pills, one labeled row per role.
fn preset_groups(settings: &Settings, cx: &Context<Window>) -> Vec<AnyElement> {
    let theme = Theme::strawberry_milk();
    let search = settings.provider == w::ProviderKind::Search;
    let groups = if search {
        &[("Web 検索", Role::Unspecified)][..]
    } else {
        GROUPS
    };
    groups
        .iter()
        .filter_map(|(heading, role)| {
            let mut presets = settings
                .presets
                .iter()
                .filter(|p| {
                    p.kind.as_known().is_some()
                        && if search {
                            p.kind == w::ProviderKind::Search
                        } else {
                            p.roles.contains(&(*role).into())
                        }
                })
                .peekable();
            presets.peek()?;
            let buttons = presets.map(|preset| preset_button(preset, cx));
            Some(
                div()
                    .w_full()
                    .v_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.ink_muted)
                            .child(*heading),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(6.))
                            .children(buttons),
                    )
                    .into_any_element(),
            )
        })
        .collect()
}

fn preset_button(preset: &w::ProviderPreset, cx: &Context<Window>) -> AnyElement {
    let preset = preset.clone();
    widgets::action_button(
        format!("preset-{}", preset.label),
        preset.label.clone(),
        ButtonStyle::new(Tone::Soft),
        cx,
        move |window, gpui, cx| {
            let settings = window.editor();
            let google = schema_options::is_agent_platform(&preset.adapter);
            let keep_options = google && schema_options::is_agent_platform(&adapter(settings, cx));
            let Some(kind) = preset.kind.as_known() else {
                return;
            };
            settings.provider = kind;
            settings.set_field_value(NAME, preset.label.clone(), gpui, cx);
            settings.set_field_value(ENDPOINT, preset.endpoint.clone(), gpui, cx);
            settings.set_field_value(ADAPTER, preset.adapter.clone(), gpui, cx);
            if !keep_options {
                settings.set_field_value(OPTIONS_JSON, preset.options_json.clone(), gpui, cx);
                if google {
                    let options =
                        schema_options::Options::parse(&preset.options_json).unwrap_or_default();
                    settings.set_field_value(SCHEMA_PROJECT, options.project_id, gpui, cx);
                    settings.set_field_value(SCHEMA_LOCATION, options.location, gpui, cx);
                }
            }
            cx.notify();
        },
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
            |this| this.child(tool_chips(settings, theme, cx)),
        )
        .into_any_element()
}

/// The checkbox-style toggles for selecting tools from a fetched MCP list.
fn tool_chips(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let chips = settings.mcp_tools.iter().map(|tool| {
        let listed = settings
            .fields
            .get(TOOLS)
            .is_some_and(|(_, field)| field.text(cx).split(',').any(|name| name.trim() == tool));
        let id = tool.clone();
        widgets::action_button(
            format!("mcp-tool-{tool}"),
            tool.clone(),
            ButtonStyle::new(if listed { Tone::Mint } else { Tone::Ghost }),
            cx,
            move |window, gpui, cx| {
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
            },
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
                    "取得した MCP ツール（{} 件・クリックで許可リストに追加/解除）",
                    settings.mcp_tools.len()
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .children(chips),
        )
        .into_any_element()
}
