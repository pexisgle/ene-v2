//! Host status and the saved target in the connection settings.
//!
//! Saving writes the protected `remote.json` next to the desktop configuration file; the
//! client prefers it over local discovery on the next launch.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The whole `ホスト接続先` block: heading, mode row and the collapsible form.
pub(super) fn card(settings: &Settings, connected: bool, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let open = settings.panels.remote_host;
    let status = if connected {
        crate::ui::widgets::StatusTone::Ok.pill("接続済み", &theme)
    } else {
        crate::ui::widgets::StatusTone::Warn.pill("未接続・自動再試行中", &theme)
    };
    let toggle = widgets::action_button(
        "dev-remote-toggle",
        if open {
            "閉じる"
        } else {
            "接続先を変更"
        },
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }),
        cx,
        |window, _, cx| {
            window.editor().panels.remote_host = !window.editor().panels.remote_host;
            cx.notify();
        },
    );
    div().w_full().v_flex().gap(px(14.))
        .child(widgets::section_heading("ene ホスト", Some(status), &theme))
        .when(!connected, |body| body.child(div().text_sm().text_color(theme.ink_muted)
            .child("ホストを起動すると自動で接続します。遠隔ホストを使う場合は、URL とトークンを設定してください。")))
        .child(widgets::card(&theme)
            .child(div().w_full().h_flex().gap(px(12.)).p(px(16.))
                .child(div().v_flex().min_w_0().flex_1().gap(px(4.))
                    .child(div().text_xs().text_color(theme.ink_muted).child("既定の接続先"))
                    .child(div().text_sm().truncate().child(settings.remote_current.clone().unwrap_or_else(|| "この端末のホスト（自動検出）".into()))))
                .child(toggle))
            .when(open, |card| card.child(form(settings, cx))))
        .into_any_element()
}

fn form(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let endpoint = settings.remote_endpoint.read(cx).value().trim().to_owned();
    let has_token = !settings
        .remote_token
        .read(cx)
        .unmask_value()
        .trim()
        .is_empty();
    let invalid = (!endpoint.is_empty() && ene_rpc::validate_remote_endpoint(&endpoint).is_err())
        .then_some("HTTPS のホスト URL を /rpc まで入力してください。");
    let can_save = !endpoint.is_empty() && has_token && invalid.is_none();
    let has_current = settings.remote_current.is_some();
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .p(px(16.))
        .v_flex()
        .gap(px(10.))
        .child(widgets::labeled_field(
            "ホストの URL（https://…/rpc）",
            Input::new(&settings.remote_endpoint),
            &theme,
        ))
        .child(widgets::labeled_field(
            "認証トークン（Bearer）",
            Input::new(&settings.remote_token).mask_toggle(),
            &theme,
        ))
        .child(div().text_xs().text_color(theme.ink_muted).child("設定した接続先は次にホストへ接続するときに使います。起動時に指定した接続ファイルがあれば、そちらが優先されます。"))
        .when_some(invalid, |this, message| {
            this.child(widgets::field_error(message))
        })
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(widgets::action_button(
                    "dev-remote-clear",
                    "ローカルに戻す",
                    ButtonStyle::new(Tone::Ghost)
                        .icon(Icon::RefreshCw)
                        .enabled(has_current),
                    cx,
                    |window, gpui, cx| {
                        window.apply_settings(Action::RemoteHost(None), cx);
                        window
                            .editor()
                            .remote_endpoint
                            .update(cx, |input, cx| input.set_value("", gpui, cx));
                        window
                            .editor()
                            .remote_token
                            .update(cx, |input, cx| input.set_value("", gpui, cx));
                        cx.notify();
                    },
                ))
                .child(widgets::action_button(
                    "dev-remote-save",
                    "遠隔接続先を保存",
                    ButtonStyle::new(Tone::Primary)
                        .icon(Icon::Lock)
                        .enabled(can_save),
                    cx,
                    |window, gpui, cx| {
                        let settings = window.editor();
                        let endpoint = settings.remote_endpoint.read(cx).value().trim().to_owned();
                        let token = settings
                            .remote_token
                            .read(cx)
                            .unmask_value()
                            .trim()
                            .to_owned();
                        settings
                            .remote_token
                            .update(cx, |input, cx| input.set_value("", gpui, cx));
                        window.apply_settings(
                            Action::RemoteHost(Some(crate::network::HostTarget {
                                endpoint,
                                token,
                            })),
                            cx,
                        );
                    },
                )),
        )
        .into_any_element()
}
