//! The API key editor for one connection.
//!
//! The stored key never comes back from the host, so the field starts empty and
//! only replaces the credential when it is filled.

use super::*;

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let field = settings.fields.first().and_then(|(_, field)| match field {
        FieldInput::Line(input) => Some(Input::new(input).mask_toggle()),
        FieldInput::Multi(_) => None,
    });
    div()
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
        })
        .child(forms::footer(settings, Form::Credential, cx))
        .into_any_element()
}
