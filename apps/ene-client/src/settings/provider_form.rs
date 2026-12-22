//! The connection editor for providers and MCP servers: categorized presets,
//! the MCP transport and only the fields the chosen kind uses.

use super::save::split_list;
use super::*;
use crate::ui::widgets::ButtonStyle;

/// Field index of the connection name.
pub(super) const NAME: usize = 0;
pub(super) const ENDPOINT: usize = 1;
pub(super) const COMMAND: usize = 2;
pub(super) const ARGS: usize = 3;
pub(super) const PLUGIN_ID: usize = 4;
pub(super) const PROVIDER: usize = 5;
pub(super) const CREDENTIAL_ENV: usize = 6;
pub(super) const TOOLS: usize = 7;
pub(super) const ADAPTER: usize = 8;
pub(super) const OPTIONS_JSON: usize = 9;
pub(super) const CWD: usize = 10;
pub(super) const ENV: usize = 11;
pub(super) const SECRET_ENV: usize = 12;
pub(super) const AUTH_HEADER: usize = 13;
pub(super) const HEADERS: usize = 14;
/// The key a new connection is saved with; editing replaces it in its own form.
pub(super) const API_KEY: usize = 15;

const ENV_PLACEHOLDER: &str = "環境変数（KEY=VALUE を改行区切り）";
const HEADERS_PLACEHOLDER: &str = "カスタムヘッダー（Name: Value を改行区切り）";
const CWD_PLACEHOLDER: &str = "作業ディレクトリ（cwd）";

/// The two MCP transports; a model connection has one kind of its own.
const MCP_KINDS: [(w::ProviderKind, &str); 2] = [
    (w::ProviderKind::McpHttp, "MCP HTTP"),
    (w::ProviderKind::McpStdio, "MCP stdio"),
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
    vec![
        FieldSpec::line("名前", connection.name.clone()),
        FieldSpec::line("URL", connection.endpoint.clone()),
        FieldSpec::line("コマンド", connection.command.clone()),
        FieldSpec::multi("引数（1行に1つ）", connection.args.join("\n"), 3),
        FieldSpec::line("プラグイン ID", connection.plugin_id.clone()),
        FieldSpec::line("プロバイダー ID", connection.provider.clone()),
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
        FieldSpec::line(CWD_PLACEHOLDER, connection.cwd.clone()),
        FieldSpec::multi(ENV_PLACEHOLDER, env.join("\n"), 3),
        FieldSpec::line(
            "秘密情報を渡す環境変数名（secret_env_var）",
            connection.secret_env_var.clone(),
        ),
        FieldSpec::line(
            "認証ヘッダー名（空欄時は Bearer）",
            connection.auth_header.clone(),
        ),
        FieldSpec::multi(HEADERS_PLACEHOLDER, headers.join("\n"), 3),
        FieldSpec::masked("API キー（ローカル接続時は空欄可）", String::new()),
    ]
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
        .child(widgets::section_heading(
            if is_mcp(settings.connection.kind.as_known()) {
                "MCP を追加"
            } else {
                "プロバイダーを追加"
            },
            None,
            theme,
        ))
        .child(render(settings, cx))
        .into_any_element()
}

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let advanced = settings.provider_advanced;
    let kind = settings
        .connection
        .kind
        .as_known()
        .unwrap_or(w::ProviderKind::Model);
    // MCP stdio servers and ACP agents are both commands the host runs.
    let stdio = matches!(kind, w::ProviderKind::McpStdio | w::ProviderKind::Agent);
    let fields = |indices: &[usize]| {
        indices
            .iter()
            .map(|&i| forms::plain_field(settings, i))
            .collect::<Vec<_>>()
    };
    let extra: &[usize] = match kind {
        w::ProviderKind::McpStdio => &[CWD, ENV, SECRET_ENV],
        w::ProviderKind::Agent => &[CWD, ENV],
        w::ProviderKind::McpHttp => &[CREDENTIAL_ENV, AUTH_HEADER, HEADERS],
        // The service picker fills in the package; its IDs are for hand edits.
        w::ProviderKind::Model => &[PLUGIN_ID, PROVIDER, CREDENTIAL_ENV],
        _ => &[ADAPTER, CREDENTIAL_ENV],
    };
    div()
        .w_full()
        .v_flex()
        .gap(px(12.))
        .when(
            matches!(kind, w::ProviderKind::Model | w::ProviderKind::Agent),
            |body| body.child(preset_picker(settings, &theme, cx)),
        )
        .when(is_mcp(Some(kind)), |body| {
            body.child(kind_picker(settings, &theme, cx))
        })
        .child(forms::plain_field(settings, NAME))
        .when(!stdio, |body| {
            body.child(forms::plain_field(settings, ENDPOINT))
        })
        // A URL with no service picked is saved as a compatible server too.
        .when(
            kind == w::ProviderKind::Model
                && matches!(adapter(settings, cx).as_str(), "" | COMPATIBLE),
            |body| body.child(api_picker(settings, &theme, cx)),
        )
        .when(
            settings.creating(Form::Provider)
                && matches!(kind, w::ProviderKind::Model | w::ProviderKind::McpHttp),
            |body| body.child(key_field(settings, &theme, cx)),
        )
        .when(stdio, |body| body.children(fields(&[COMMAND, ARGS])))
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
                    .child(enabled_row(settings, &theme, cx))
                    .children(fields(extra))
                    .child(forms::plain_field(settings, OPTIONS_JSON)),
            )
        })
        .child(forms::footer(settings, Form::Provider, cx))
        .into_any_element()
}

fn kind_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let current = settings.connection.kind;
    let select = widgets::deferred_value(cx, |window, value: &String, _, cx| {
        if let Some((kind, _)) = MCP_KINDS.iter().find(|(_, label)| *label == value) {
            window.editor().connection.kind = (*kind).into();
            cx.notify();
        }
    });
    widgets::labeled_field(
        "接続方式",
        Picker {
            id: "provider-kind".into(),
            selected: MCP_KINDS
                .iter()
                .find(|(k, _)| current == *k)
                .map_or("", |(_, label)| *label)
                .to_owned(),
            choices: MCP_KINDS
                .iter()
                .map(|(_, label)| Choice::plain((*label).to_owned()))
                .collect(),
            placeholder: "方式を選択",
            on_select: select,
        },
        theme,
    )
}

/// The adapter of a server that only speaks OpenAI's protocol.
pub(super) const COMPATIBLE: &str = "openai-compatible";

/// The completion APIs an OpenAI-compatible server may serve: the `api` value
/// its options carry, the label and what the choice means.
const COMPATIBLE_APIS: [(&str, &str, &str); 2] = [
    ("chat", "Chat Completions", "互換サーバーのほとんどが対応"),
    (
        "responses",
        "Responses",
        "OpenAI の新しい API。対応するサーバーのみ",
    ),
];

/// The `api` an options JSON names; `chat` when it names none or is not JSON.
fn compatible_api(options: &str) -> &'static str {
    let named = serde_json::from_str::<serde_json::Value>(options)
        .ok()
        .and_then(|options| options.get("api")?.as_str().map(str::to_owned));
    COMPATIBLE_APIS
        .iter()
        .find(|(api, ..)| Some(*api) == named.as_deref())
        .map_or("chat", |(api, ..)| api)
}

/// `options` naming `api`, keeping every other option; `None` when `options`
/// is not a JSON object. Chat Completions is the default, so choosing it
/// leaves no `api` behind.
fn with_compatible_api(options: &str, api: &str) -> Option<String> {
    let mut value = if options.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str::<serde_json::Value>(options).ok()?
    };
    let object = value.as_object_mut()?;
    if api == "chat" {
        object.remove("api");
    } else {
        object.insert("api".into(), api.into());
    }
    Some(if object.is_empty() {
        String::new()
    } else {
        value.to_string()
    })
}

/// The API picker of an OpenAI-compatible server, kept in the options JSON.
fn api_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let selected = compatible_api(&settings.fields[OPTIONS_JSON].1.text(cx));
    let select = widgets::deferred_value(cx, |window, api: &String, gpui, cx| {
        let settings = window.editor();
        let options = settings.fields[OPTIONS_JSON].1.text(cx);
        match with_compatible_api(&options, api) {
            Some(options) => {
                settings.set_field_value(OPTIONS_JSON, options, gpui, cx);
                settings.form_error = None;
            }
            None => {
                settings.form_error =
                    Some("詳細設定（JSON）を JSON オブジェクトに直してから API を選んでください。");
            }
        }
        cx.notify();
    });
    widgets::labeled_field(
        "API",
        Picker {
            id: "provider-compatible-api".into(),
            placeholder: "API を選択",
            selected: selected.to_owned(),
            choices: COMPATIBLE_APIS
                .iter()
                .map(|(api, label, detail)| Choice {
                    value: (*api).to_owned(),
                    label: (*label).to_owned(),
                    detail: Some((*detail).to_owned()),
                })
                .collect(),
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

/// The preset the form's name and adapter still describe.
fn selected_preset<'a>(settings: &'a Settings, cx: &App) -> Option<&'a w::ProviderPreset> {
    let name = settings.fields.get(NAME)?.1.text(cx);
    let current_adapter = adapter(settings, cx);
    settings.presets.iter().find(|p| {
        p.label == name && p.kind == settings.connection.kind && p.adapter == current_adapter
    })
}

/// The new connection's key, with the service's sign-up page when it has one.
fn key_field(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let Some((label, FieldInput::Line(input))) = settings.fields.get(API_KEY) else {
        return div().into_any_element();
    };
    let signup = selected_preset(settings, cx)
        .map(|p| p.signup_url.clone())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
    let row = div()
        .h_flex()
        .gap(px(4.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).mask_toggle()),
        )
        .when_some(signup, |row, url| {
            row.child(crate::ui::widgets::pill_button(
                "provider-signup",
                "キーを取得",
                ButtonStyle::new(Tone::Ghost),
                theme,
                move |_, cx| cx.open_url(&url),
            ))
        });
    widgets::labeled_field(*label, row, theme)
}

fn preset_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let choices = settings
        .presets
        .iter()
        .filter(|preset| !preset.roles.is_empty() || preset.kind == w::ProviderKind::Agent)
        // The local runtime's connection is made by its own setup page.
        .filter(|preset| preset.adapter != "local")
        .map(|preset| {
            let purpose = if preset.kind == w::ProviderKind::Agent {
                Some("作業エージェント".to_owned())
            } else {
                Role::ASSIGNABLE
                    .iter()
                    .find(|role| preset.roles.contains(&(**role).into()))
                    .map(|role| super::roles::face(*role).label.to_owned())
            };
            Choice {
                value: preset.label.clone(),
                label: preset.label.clone(),
                detail: purpose,
            }
        })
        .collect();
    let selected = selected_preset(settings, cx).map_or_else(String::new, |p| p.label.clone());
    let select = widgets::deferred_value(cx, |window, label: &String, gpui, cx| {
        let settings = window.editor();
        let Some(preset) = settings.presets.iter().find(|p| p.label == *label).cloned() else {
            return;
        };
        let Some(kind) = preset.kind.as_known() else {
            return;
        };
        settings.connection.kind = kind.into();
        settings.set_field_value(NAME, preset.label, gpui, cx);
        settings.set_field_value(ENDPOINT, preset.endpoint, gpui, cx);
        settings.set_field_value(ADAPTER, preset.adapter, gpui, cx);
        settings.set_field_value(PLUGIN_ID, preset.plugin_id, gpui, cx);
        settings.set_field_value(PROVIDER, preset.provider, gpui, cx);
        settings.set_field_value(OPTIONS_JSON, preset.options_json, gpui, cx);
        settings.set_field_value(COMMAND, preset.command, gpui, cx);
        settings.set_field_value(ARGS, preset.args.join("\n"), gpui, cx);
        settings.set_field_value(CWD, preset.cwd, gpui, cx);
        // A typed key belongs to the service it was typed for.
        settings.set_field_value(API_KEY, String::new(), gpui, cx);
        settings.form_error = None;
        cx.notify();
    });
    widgets::labeled_field(
        "サービス",
        Picker {
            id: "provider-preset".into(),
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
                    settings.connection.mcp_tools.all,
                    true,
                    theme,
                    widgets::deferred(cx, |window, _, cx| {
                        let scope = window.editor().connection.mcp_tools.get_or_insert_default();
                        scope.all = !scope.all;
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
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child("サーバーが「読み取り専用」と示すツールは確認せずに使う"),
                )
                .child(crate::ui::widgets::toggle_switch(
                    "mcp-trust-read-only",
                    settings.connection.trust_read_only,
                    true,
                    theme,
                    widgets::deferred(cx, |window, _, cx| {
                        let connection = &mut window.editor().connection;
                        connection.trust_read_only = !connection.trust_read_only;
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
        .when(!settings.connection.mcp_tools.all, |this| {
            this.child(forms::plain_field(settings, TOOLS))
        })
        .when(
            !settings.connection.mcp_tools.all && !settings.mcp_tools.is_empty(),
            |this| this.child(tool_checklist(settings, theme, cx)),
        )
        .into_any_element()
}

/// The checkbox-style toggles for selecting tools from a fetched MCP list.
fn tool_checklist(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let selection = settings.fields[TOOLS].1.text(cx);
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
                let mut list = split_list(&field.text(cx), ',');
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

#[cfg(test)]
mod compatible_api_tests {
    use super::{compatible_api, with_compatible_api};

    #[test]
    fn the_api_choice_lives_in_the_options_and_keeps_the_rest() {
        assert_eq!(compatible_api(""), "chat");
        assert_eq!(compatible_api("not json"), "chat");
        assert_eq!(compatible_api(r#"{"api":"responses"}"#), "responses");
        assert_eq!(compatible_api(r#"{"api":"soap"}"#), "chat");

        let chosen = with_compatible_api(r#"{"path":"/x"}"#, "responses").expect("object");
        assert_eq!(compatible_api(&chosen), "responses");
        assert!(chosen.contains(r#""path":"/x""#), "{chosen}");
        // Chat Completions is the default, so it leaves nothing behind.
        assert_eq!(
            with_compatible_api(r#"{"api":"responses"}"#, "chat").as_deref(),
            Some("")
        );
        assert_eq!(
            with_compatible_api("", "responses").as_deref(),
            Some(r#"{"api":"responses"}"#)
        );
        assert!(with_compatible_api("[1]", "responses").is_none());
        assert!(with_compatible_api("{oops", "responses").is_none());
    }
}
