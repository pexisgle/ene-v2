//! Connection settings are organized by the task the user is performing.

use super::*;
use crate::ui::widgets::ButtonStyle;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConnectionPage {
    #[default]
    Providers,
    Models,
    Local,
    Search,
    Mcp,
    Host,
}

impl ConnectionPage {
    fn label(self) -> &'static str {
        match self {
            Self::Providers => "プロバイダー",
            Self::Models => "モデル割り当て",
            Self::Local => "ローカルモデル",
            Self::Search => "Web 検索",
            Self::Mcp => "MCP",
            Self::Host => "ホスト",
        }
    }

    fn includes(self, connection: &w::Connection) -> bool {
        match connection.kind.as_known() {
            Some(w::ProviderKind::Search) => self == Self::Search,
            kind if is_mcp(kind) => self == Self::Mcp,
            _ => self == Self::Providers,
        }
    }
}

pub(super) fn navigation(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    use ConnectionPage::*;
    div()
        .flex_none()
        .v_flex()
        .gap(px(14.))
        .px(px(24.))
        .pt(px(20.))
        .child(
            div()
                .text_size(px(22.))
                .font_weight(gpui::FontWeight::BOLD)
                .child("接続"),
        )
        .child(
            div()
                .w_full()
                .h_flex()
                .border_b_1()
                .border_color(theme.border)
                .children([Providers, Models, Local, Search, Mcp, Host].map(|page| {
                    let active = settings.connection_page == page;
                    let press = widgets::deferred(cx, move |window, _, cx| {
                        if window.editor().connection_page != page {
                            window.editor().show_connections(page);
                            if page == Local {
                                window.apply_settings(
                                    Action::Local(crate::network::LocalAction::Refresh),
                                    cx,
                                );
                            }
                            cx.notify();
                        }
                    });
                    gpui::base::Button::new(gpui::SharedString::from(format!("nav-{page:?}")))
                        .accessibility_label(page.label())
                        .selected(active)
                        .px(px(10.))
                        .py(px(8.))
                        .text_sm()
                        .font_weight(if active {
                            gpui::FontWeight::BOLD
                        } else {
                            gpui::FontWeight::MEDIUM
                        })
                        .text_color(if active {
                            theme.accent_soft_fg
                        } else {
                            theme.ink_muted
                        })
                        .border_b_2()
                        .border_color(if active {
                            theme.accent
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|style| style.bg(theme.bg_blush))
                        .focus_visible(|style| style.bg(theme.accent_soft))
                        .child(page.label())
                        .on_click(move |_, gpui, cx| press(gpui, cx))
                })),
        )
}

pub(super) fn render(
    settings: &Settings,
    snapshot: &w::Snapshot,
    studio: Studio<'_>,
    cx: &Context<Window>,
) -> AnyElement {
    use ConnectionPage::*;
    let theme = Theme::strawberry_milk();
    let page = settings.connection_page;
    if page == Host {
        return remote::card(settings, studio.connected, cx);
    }
    if !studio.connected {
        return empty_state(
            "ホストに接続していません",
            "接続すると、ホストに保存した設定を編集できます。",
            Some(widgets::action_button(
                "offline-host",
                "ホスト接続を開く",
                Tone::Soft,
                cx,
                |window, _, cx| {
                    window.editor().show_connections(Host);
                    cx.notify();
                },
            )),
            &theme,
        );
    }
    if page == Local {
        return local_models::page(settings, studio, cx);
    }
    if page == Models {
        return snapshot
            .companions
            .iter()
            .find(|row| row.id == studio.companion_id)
            .map_or_else(
                || {
                    empty_state(
                        "コンパニオンが選ばれていません",
                        "コンパニオンを選ぶと、用途ごとにモデルを指定できます。",
                        None,
                        &theme,
                    )
                },
                |companion| {
                    if companion.models.is_empty()
                        && !settings
                            .data
                            .connections
                            .iter()
                            .any(|c| c.enabled && Providers.includes(c))
                    {
                        empty_state(
                            "モデルの接続先がありません",
                            "プロバイダーを追加するか、登録済みの接続先を有効にしてください。",
                            Some(widgets::action_button(
                                "models-open-providers",
                                "プロバイダーを開く",
                                Tone::Soft,
                                cx,
                                |window, _, cx| {
                                    window.show_connections(Providers);
                                    cx.notify();
                                },
                            )),
                            &theme,
                        )
                    } else {
                        roles::table(settings, companion, &theme, cx)
                    }
                },
            );
    }
    if settings.pending_connection_write.is_some() {
        return div()
            .py(px(16.))
            .text_sm()
            .child("接続先を保存しています…")
            .into_any_element();
    }
    if settings.creating(Form::Provider) {
        return provider_form::new_form(settings, &theme, cx);
    }
    let mut rows = settings
        .data
        .connections
        .iter()
        .filter(|connection| page.includes(connection))
        .peekable();
    let mut body = div().v_flex().w_full().gap(px(12.));
    if page == Search {
        body = body.child(settings.search.render(settings, cx));
    }
    let (title, empty_title, help) = match page {
        Providers => (
            "登録したプロバイダー",
            "プロバイダーを追加しましょう",
            "対話モデルや音声サービスの接続先を登録します。",
        ),
        Mcp => (
            "MCP サーバー",
            "MCP サーバーは未登録です",
            "サーバーを追加して、作業モデルが使えるツールを選びます。",
        ),
        Search => ("登録した検索先", "", ""),
        Models | Local | Host => unreachable!(),
    };
    let add = add_button(page, cx);
    if rows.peek().is_some() {
        body = body
            .child(widgets::section_heading(title, add, &theme))
            .children(rows.map(|connection| connection_row::row(settings, connection, &theme, cx)));
    } else if page != Search {
        body = body.child(empty_state(empty_title, help, add, &theme));
    }
    body.into_any_element()
}

/// Opens the connection editor for a new provider or MCP server.
fn add_button(page: ConnectionPage, cx: &Context<Window>) -> Option<AnyElement> {
    use ConnectionPage::*;
    let (id, label, kind) = match page {
        Providers => ("new-provider", "プロバイダーを追加", w::ProviderKind::Model),
        Mcp => ("new-mcp", "MCP を追加", w::ProviderKind::McpStdio),
        _ => return None,
    };
    Some(widgets::action_button(
        id,
        label,
        ButtonStyle::new(Tone::Primary).icon(Icon::Plus),
        cx,
        move |window, gpui, cx| {
            let settings = window.editor();
            let connection = w::Connection {
                kind: kind.into(),
                enabled: true,
                mcp_tools: is_mcp(Some(kind))
                    .then(|| w::McpToolScope {
                        all: true,
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            };
            settings.open(
                Form::Provider,
                String::new(),
                provider_form::specs(&connection),
                gpui,
                cx,
            );
            settings.connection = connection;
            settings.expanded_connection = None;
            cx.notify();
        },
    ))
}

fn empty_state(
    title: &'static str,
    hint: &'static str,
    action: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .v_flex()
        .items_center()
        .gap(px(12.))
        .py(px(36.))
        .px(px(16.))
        .rounded(px(14.))
        .bg(theme.bg_blush)
        .child(crate::ui::icons::icon(Icon::Plug, 26., theme.accent))
        .child(
            div()
                .text_lg()
                .font_weight(gpui::FontWeight::BOLD)
                .child(title),
        )
        .child(div().text_sm().text_color(theme.ink_muted).child(hint))
        .children(action)
        .into_any_element()
}

pub(super) fn is_mcp(kind: Option<w::ProviderKind>) -> bool {
    matches!(
        kind,
        Some(w::ProviderKind::McpHttp | w::ProviderKind::McpStdio)
    )
}
