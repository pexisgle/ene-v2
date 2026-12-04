//! The API key editor for one connection.
//!
//! The stored key never comes back from the host, so the field starts empty and
//! only replaces the credential when it is filled. Sakura connections can hand
//! the same key to their siblings in one write.

use super::*;

/// Whether a connection speaks to the Sakura AI Engine.
pub(super) fn is_sakura(connection: &w::Connection) -> bool {
    connection.kind == w::ProviderKind::Plugin
        && connection.plugin_id == "sakura"
        && url::Url::parse(&connection.endpoint).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("api.ai.sakura.ad.jp")
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

/// Every Sakura connection, so one key can be applied to all of them.
pub(super) fn sakura_connections(connections: &[w::Connection]) -> Vec<w::Connection> {
    connections
        .iter()
        .filter(|connection| is_sakura(connection))
        .cloned()
        .collect()
}

/// How many other Sakura connections the edited key could also reach.
fn siblings(settings: &Settings) -> usize {
    if !is_sakura(&settings.connection) {
        return 0;
    }
    settings
        .data
        .connections
        .iter()
        .filter(|connection| connection.id != settings.connection.id && is_sakura(connection))
        .count()
}

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let field = settings.fields.first().and_then(|(_, field)| match field {
        FieldInput::Line(input) => Some(Input::new(input).mask_toggle()),
        FieldInput::Multi(_) => None,
    });
    let others = siblings(settings);
    let bulk = settings.credential_bulk;
    let mut body = div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .child(div().text_xs().text_color(theme.ink_muted).child(
            if settings.connection.credential_configured {
                "新しい API キーを保存すると、登録済みのキーを置き換えます。"
            } else {
                "この接続先の認証に使う API キーを入力してください。"
            },
        ))
        .when_some(field, |body, field| {
            body.child(widgets::labeled_field("API キー", field, &theme))
        });
    if others > 0 {
        body = body.child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(format!("他のさくら接続にも適用（{others} 件）")),
                )
                .child(crate::ui::widgets::toggle_switch(
                    "credential-bulk",
                    bulk,
                    true,
                    &theme,
                    widgets::deferred(cx, |window, _, cx| {
                        let bulk = window.editor().credential_bulk;
                        window.editor().credential_bulk = !bulk;
                        cx.notify();
                    }),
                )),
        );
    }
    body.child(forms::footer(settings, Form::Credential, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(plugin_id: &str, endpoint: &str) -> w::Connection {
        w::Connection {
            kind: w::ProviderKind::Plugin.into(),
            plugin_id: plugin_id.into(),
            endpoint: endpoint.into(),
            ..Default::default()
        }
    }

    #[test]
    fn bulk_keys_require_the_official_https_origin() {
        for url in [
            "",
            "http://api.ai.sakura.ad.jp/v1",
            "https://api.ai.sakura.ad.jp:444/v1",
            "https://elsewhere.example/api.ai.sakura.ad.jp",
            "https://api.ai.sakura.ad.jp.example",
        ] {
            assert!(!is_sakura(&connection("sakura", url)));
        }
        let mut stdio = connection("sakura", "https://api.ai.sakura.ad.jp/v1");
        stdio.kind = w::ProviderKind::McpStdio.into();
        assert!(!is_sakura(&stdio));
        assert!(is_sakura(&connection(
            "sakura",
            "https://api.ai.sakura.ad.jp/v1"
        )));
        assert!(!is_sakura(&connection(
            "openai",
            "https://api.ai.sakura.ad.jp/v1"
        )));
    }

    #[test]
    fn only_the_sakura_family_is_collected_for_a_bulk_key() {
        let connections = vec![
            connection("sakura", "https://api.ai.sakura.ad.jp:443/v1"),
            connection("sakura", "https://api.ai.sakura.ad.jp/v1"),
            connection("openai", "https://api.openai.com/v1"),
        ];
        assert_eq!(sakura_connections(&connections).len(), 2);
    }
}
