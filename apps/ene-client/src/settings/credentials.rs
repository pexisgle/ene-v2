//! The API key editor for one connection.
//!
//! The stored key never comes back from the host, so the field starts empty and
//! only replaces the credential when it is filled. Sakura connections can hand
//! the same key to their siblings in one write.

use super::*;

/// Whether a connection speaks to the Sakura AI Engine.
pub(super) fn is_sakura(connection: &w::Connection) -> bool {
    connection.adapter == "sakura"
        || connection
            .endpoint
            .to_ascii_lowercase()
            .contains("api.ai.sakura.ad.jp")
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
    sakura_connections(&settings.data.connections)
        .iter()
        .filter(|connection| connection.id != settings.connection.id)
        .count()
}

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let revealed = settings
        .fields
        .first()
        .is_some_and(|(_, field)| !field.masked(cx));
    let toggle = widgets::deferred(cx, move |window, gpui, cx| {
        let settings = window.editor();
        let masked = settings
            .fields
            .first()
            .is_none_or(|(_, field)| field.masked(cx));
        settings.set_credential_masked(!masked, gpui, cx);
        cx.notify();
    });
    let field = settings
        .fields
        .first()
        .map_or_else(|| div().into_any_element(), |(_, field)| field.render());
    let others = siblings(settings);
    let bulk = settings.credential_bulk;
    let mut body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("保存済みの鍵は表示されません。入力して確定すると置き換えます。"),
        )
        .child(widgets::secret_field(
            "credential-reveal",
            "API キー",
            field,
            revealed,
            &theme,
            toggle,
        ));
    if others > 0 {
        body = body.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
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
    body.child(forms::footer(Form::Credential, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(adapter: &str, endpoint: &str) -> w::Connection {
        w::Connection {
            adapter: adapter.into(),
            endpoint: endpoint.into(),
            ..Default::default()
        }
    }

    #[test]
    fn sakura_connections_are_recognized_by_adapter_or_endpoint() {
        assert!(is_sakura(&connection("sakura", "")));
        assert!(is_sakura(&connection("", "https://api.ai.sakura.ad.jp/v1")));
        assert!(!is_sakura(&connection("", "https://api.openai.com/v1")));
    }

    #[test]
    fn only_the_sakura_family_is_collected_for_a_bulk_key() {
        let connections = vec![
            connection("sakura", ""),
            connection("", "https://api.ai.sakura.ad.jp/v1"),
            connection("", "https://api.openai.com/v1"),
        ];
        assert_eq!(sakura_connections(&connections).len(), 2);
    }
}
