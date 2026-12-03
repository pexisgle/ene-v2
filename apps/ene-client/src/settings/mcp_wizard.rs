//! The three-mode MCP add wizard.
//!
//! An MCP server is one of three shapes: an `npx` package, an HTTP endpoint or
//! a local command. The mode picks the shape, the primary fields stay short,
//! and the environment, headers and working directory hide behind one
//! disclosure line.

use super::save::parse_kv_lines;
use super::*;
use crate::ui::widgets::ButtonStyle;
use gpui::component::input::Textarea;

const NAME_PLACEHOLDER: &str = "名前（例: ファイルサーバー）";
const ARGS_PLACEHOLDER: &str = "追加の引数（1行に1つ）";
const ENV_PLACEHOLDER: &str = "環境変数（KEY=VALUE を改行区切り）";
const HEADERS_PLACEHOLDER: &str = "カスタムヘッダー（Name: Value を改行区切り）";
const CWD_PLACEHOLDER: &str = "作業ディレクトリ（cwd）";

/// The three ways a connection can speak MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::settings) enum Mode {
    Npx,
    Http,
    Command,
}

impl Mode {
    const ALL: [Self; 3] = [Self::Npx, Self::Http, Self::Command];

    const fn label(self) -> &'static str {
        match self {
            Self::Npx => "npx",
            Self::Http => "URL (HTTP)",
            Self::Command => "ローカルコマンド",
        }
    }

    const fn target_label(self) -> &'static str {
        match self {
            Self::Npx => "パッケージ名（例: @modelcontextprotocol/server-filesystem）",
            Self::Http => "MCP エンドポイント URL",
            Self::Command => "実行コマンド（例: python）",
        }
    }

    /// Whether the server is started as a child process.
    const fn stdio(self) -> bool {
        !matches!(self, Self::Http)
    }
}

pub(in crate::settings) struct McpWizard {
    mode: Mode,
    name: Entity<InputState>,
    target: Entity<InputState>,
    args: Entity<TextareaState>,
    env: Entity<TextareaState>,
    headers: Entity<TextareaState>,
    cwd: Entity<InputState>,
    advanced: bool,
    error: Option<&'static str>,
}

impl McpWizard {
    pub(in crate::settings) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            mode: Mode::Npx,
            name: line_input(window, cx, NAME_PLACEHOLDER, "", false),
            target: line_input(window, cx, Mode::Npx.target_label(), "", false),
            args: multiline_input(window, cx, ARGS_PLACEHOLDER, "", 3),
            env: multiline_input(window, cx, ENV_PLACEHOLDER, "", 3),
            headers: multiline_input(window, cx, HEADERS_PLACEHOLDER, "", 3),
            cwd: line_input(window, cx, CWD_PLACEHOLDER, "", false),
            advanced: false,
            error: None,
        }
    }

    /// Rebinds every input to the studio window, keeping the typed values.
    pub(in crate::settings) fn rebind(
        &mut self,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        for (input, label) in [
            (&mut self.name, NAME_PLACEHOLDER),
            (&mut self.target, self.mode.target_label()),
            (&mut self.cwd, CWD_PLACEHOLDER),
        ] {
            let text = input.read(cx).value();
            *input = line_input(window, cx, label, text, false);
        }
        for (area, label) in [
            (&mut self.args, ARGS_PLACEHOLDER),
            (&mut self.env, ENV_PLACEHOLDER),
            (&mut self.headers, HEADERS_PLACEHOLDER),
        ] {
            let text = area.read(cx).value();
            *area = multiline_input(window, cx, label, text, 3);
        }
    }

    pub(in crate::settings) fn render(&self, theme: &Theme, cx: &Context<Window>) -> AnyElement {
        let mode = self.mode;
        let select_mode = widgets::deferred_value(cx, |window, value: &String, gpui, cx| {
            let Some(candidate) = Mode::ALL.into_iter().find(|mode| mode.label() == value) else {
                return;
            };
            let wizard = &mut window.editor().mcp;
            if wizard.mode != candidate {
                wizard.target = line_input(gpui, cx, candidate.target_label(), "", false);
                wizard.error = None;
                wizard.mode = candidate;
                wizard.advanced = false;
                cx.notify();
            }
        });
        let disclosure = widgets::disclosure_row(
            "mcp-advanced",
            if mode.stdio() {
                "詳細設定（環境変数・作業ディレクトリ）"
            } else {
                "詳細設定（HTTP ヘッダー）"
            },
            self.advanced,
            theme,
            widgets::deferred(cx, |window, _, cx| {
                let wizard = &mut window.editor().mcp;
                wizard.advanced = !wizard.advanced;
                cx.notify();
            }),
        );
        let primary = widgets::inset_section(theme)
            .child(widgets::labeled_field(
                "名前",
                Input::new(&self.name),
                theme,
            ))
            .child(widgets::labeled_field(
                mode.target_label(),
                Input::new(&self.target),
                theme,
            ))
            .when(mode.stdio(), |section| {
                section.child(widgets::labeled_field(
                    ARGS_PLACEHOLDER,
                    Textarea::new(&self.args),
                    theme,
                ))
            })
            .child(disclosure)
            .when_some(self.error, |body, message| {
                body.child(widgets::field_error(message))
            });
        let mut card = widgets::card(theme)
            .child(
                div()
                    .w_full()
                    .px(px(16.))
                    .py(px(12.))
                    .h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.ink)
                            .child("MCP を追加"),
                    )
                    .child(
                        div().w(px(176.)).child(Picker {
                            id: "mcp-transport",
                            selected: mode.label().to_owned(),
                            placeholder: "接続方法を選ぶ",
                            choices: Mode::ALL
                                .into_iter()
                                .map(|mode| Choice::plain(mode.label().to_owned()))
                                .collect(),
                            on_select: select_mode,
                        }),
                    ),
            )
            .child(primary);
        if self.advanced {
            card = card.child(self.advanced_section(theme));
        }
        card.child(self.footer(mode, theme, cx)).into_any_element()
    }

    fn advanced_section(&self, theme: &Theme) -> AnyElement {
        let section = widgets::inset_section(theme);
        if self.mode.stdio() {
            section
                .child(widgets::labeled_field(
                    "環境変数",
                    Textarea::new(&self.env),
                    theme,
                ))
                .child(widgets::labeled_field(
                    "作業ディレクトリ",
                    Input::new(&self.cwd),
                    theme,
                ))
                .into_any_element()
        } else {
            section
                .child(widgets::labeled_field(
                    "カスタムヘッダー",
                    Textarea::new(&self.headers),
                    theme,
                ))
                .into_any_element()
        }
    }

    fn footer(&self, mode: Mode, theme: &Theme, cx: &Context<Window>) -> AnyElement {
        div()
            .w_full()
            .border_t_1()
            .border_color(theme.border)
            .px(px(16.))
            .py(px(12.))
            .h_flex()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(match mode {
                        Mode::Npx => "npx は初回起動時にパッケージを取得します。",
                        Mode::Http => "HTTP の MCP はヘッダーで認証する場合があります。",
                        Mode::Command => "コマンドはホスト上で実行されます。",
                    }),
            )
            .child(widgets::action_button(
                "mcp-cancel",
                "キャンセル",
                Tone::Ghost,
                cx,
                |window, _, cx| {
                    window.editor().panels.add_mcp = false;
                    cx.notify();
                },
            ))
            .child(widgets::action_button(
                "mcp-add",
                "追加する",
                ButtonStyle::new(Tone::Primary).icon(Icon::Check),
                cx,
                |window, _, cx| {
                    let connection = match window.editor().mcp.action(cx) {
                        Ok(connection) => connection,
                        Err(error) => {
                            window.editor().mcp.error = Some(error);
                            cx.notify();
                            return;
                        }
                    };
                    window.save_connection_draft(
                        w::ConnectionChange {
                            mutation: mutation(0),
                            connection: Some(connection).into(),
                            ..Default::default()
                        },
                        cx,
                    );
                },
            ))
            .into_any_element()
    }

    /// Validates the target and advanced fields before creating a connection.
    fn action(&self, cx: &App) -> Result<w::Connection, &'static str> {
        let target = self.target.read(cx).value().trim().to_owned();
        if target.is_empty() {
            return Err("パッケージ名、URL またはコマンドを入力してください。");
        }
        let name = self.name.read(cx).value().trim().to_owned();
        let mut connection = w::Connection {
            name: if name.is_empty() {
                target.clone()
            } else {
                name
            },
            kind: if self.mode.stdio() {
                w::ProviderKind::McpStdio.into()
            } else {
                w::ProviderKind::McpHttp.into()
            },
            enabled: true,
            ..Default::default()
        };
        match self.mode {
            Mode::Npx => {
                connection.command = "npx".into();
                connection.args.push("-y".into());
                connection.args.push(target);
            }
            Mode::Command => connection.command = target,
            Mode::Http => {
                connection.endpoint = target;
                connection.headers = parse_kv_lines(&self.headers.read(cx).value(), ':')?;
                return Ok(connection);
            }
        }
        connection.cwd = self.cwd.read(cx).value().trim().to_owned();
        connection.env = parse_kv_lines(&self.env.read(cx).value(), '=')?;
        connection.args.extend(
            self.args
                .read(cx)
                .value()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
        Ok(connection)
    }
}
