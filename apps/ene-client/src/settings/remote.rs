//! The remote HTTPS host section of `この端末`.
//!
//! Saving writes the protected `remote.json` next to the desktop configuration file; the
//! client prefers it over local discovery on the next launch.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The whole `ホスト接続先` block: heading, mode row and the collapsible form.
pub(super) fn card(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let open = settings.panels.remote_host;
    let pill = if let Some(endpoint) = &settings.remote_current {
        crate::ui::widgets::status_pill(
            format!("遠隔 HTTPS ({endpoint})"),
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
    } else {
        crate::ui::widgets::status_pill(
            "ローカル（自動検出）",
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
    };
    let toggle = widgets::action_button(
        "dev-remote-toggle",
        if open { "閉じる" } else { "遠隔設定" },
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }),
        cx,
        |window, _, cx| {
            window.editor().panels.remote_host = !window.editor().panels.remote_host;
            cx.notify();
        },
    );
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child("ホスト接続先"),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(
                    "既定はローカルホスト（自動検出）です。Tailscale Serve や HTTPS リバースプロキシ経由で遠隔ホストへ接続することもできます。",
                ),
        )
        .child(
            widgets::card(&theme)
                .child(widgets::row_frame(
                    false,
                    "接続モード",
                    Some(pill),
                    toggle,
                    &theme,
                ))
                .when(open, |this| this.child(form(settings, cx))),
        )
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
    let invalid = (!endpoint.is_empty())
        .then(|| ene_rpc::validate_remote_endpoint(&endpoint).err())
        .flatten()
        .map(|error| error.to_string());
    let can_save = !endpoint.is_empty() && has_token && invalid.is_none();
    let has_current = settings.remote_current.is_some();
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(widgets::labeled_field(
            "遠隔エンドポイント（HTTPS /rpc 必須）",
            Input::new(&settings.remote_endpoint),
            &theme,
        ))
        .child(widgets::labeled_field(
            "認証トークン（Bearer）",
            Input::new(&settings.remote_token).mask_toggle(),
            &theme,
        ))
        .when_some(invalid, |this, message| {
            this.child(div().text_xs().text_color(theme.danger_fg).child(message))
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(widgets::action_button(
                    "dev-remote-clear",
                    "ローカルに戻す",
                    ButtonStyle::new(Tone::Ghost)
                        .icon(Icon::Refresh)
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
                            Action::RemoteHost(Some(crate::network::RemoteHost {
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

/// Reads the saved remote endpoint from the protected config beside the desktop
/// settings file, so the GUI can show what it will connect to next launch.
pub(in crate::settings) fn read_host(config: &Path) -> Option<String> {
    let path = crate::network::remote_path(config);
    let handle = std::fs::File::open(path).ok()?;
    if private_fs::verify(&handle).is_err() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_reader(handle).ok()?;
    value
        .get("endpoint")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}
