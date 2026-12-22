//! The host's own runtime: how much of the machine its models may use, and
//! the update of its engines. Its models are picked, downloaded and removed
//! where every other model is, in the role editor.

use super::*;

/// The resource levels, as the host names them, with what each means.
const LEVELS: [(&str, &str, &str); 3] = [
    (
        "light",
        "控えめ（おすすめ）",
        "普段使いのアプリ程度。常駐するモデルは CPU で小さく、GPU は使うときだけ短時間使います。",
    ),
    (
        "standard",
        "標準",
        "常駐するモデルにも GPU を少し使い、使い終わったモデルを 10 分保ちます。",
    ),
    (
        "generous",
        "積極",
        "大きなモデルを優先します。ゲームなど他の重い作業と同時に使うときは向きません。",
    ),
];

pub(super) fn page(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let selected = if settings.data.resource_level.is_empty() {
        LEVELS[0].0.to_owned()
    } else {
        settings.data.resource_level.clone()
    };
    let help = LEVELS
        .iter()
        .find(|(level, ..)| *level == selected)
        .map_or("", |(_, _, help)| help);
    let choices = LEVELS
        .iter()
        .map(|(level, label, _)| Choice {
            value: (*level).to_owned(),
            label: (*label).to_owned(),
            detail: None,
        })
        .collect();
    let select = widgets::deferred_value(cx, |window, level: &String, _, cx| {
        window.apply_settings(Action::ResourceLevel(level.clone()), cx);
    });
    let update = widgets::action_button(
        "local-update",
        "エンジンを更新",
        Tone::Ghost,
        cx,
        |window, _, cx| {
            window.apply_settings(
                Action::Install(w::InstallRequest {
                    target: Some(w::ModelRef {
                        connection_id: LOCAL_CONNECTION.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                }),
                cx,
            );
        },
    );
    div()
        .v_flex()
        .w_full()
        .gap(px(14.))
        .child(widgets::section_heading(
            "この PC で動かすモデル",
            Some(update),
            &theme,
        ))
        .child(
            div()
                .text_sm()
                .text_color(theme.ink_muted)
                .child("モデルは「モデル割り当て」で用途ごとに選び、その場でダウンロードします。"),
        )
        .child(
            widgets::card(&theme)
                .px(px(16.))
                .py(px(12.))
                .gap(px(6.))
                .child(widgets::labeled_field(
                    "資源の使い方",
                    Picker {
                        id: "local-resource-level".into(),
                        placeholder: "資源レベル",
                        selected,
                        choices,
                        on_select: select,
                    },
                    &theme,
                ))
                .child(div().text_xs().text_color(theme.ink_muted).child(help)),
        )
        .into_any_element()
}

/// The connection to the host's own runtime, which the host keeps from the start.
pub(crate) const LOCAL_CONNECTION: &str = "ene-local";

/// Explains a host failure in Japanese, leaving unknown messages as sent.
pub(crate) fn explain(message: &str) -> &str {
    match message {
        "download cancelled" | "local server start cancelled" => "キャンセルしました。",
        "downloaded file does not match its published checksum" => {
            "ダウンロードしたファイルが公開されているチェックサムと一致しません。もう一度お試しください。"
        }
        "not enough free disk space for the local models" => "ディスクの空き容量が足りません。",
        "this machine has too little memory for the chosen roles" => {
            "この環境のメモリでは選んだモデルを動かせません。"
        }
        "download source unreachable" | "download interrupted" => {
            "ダウンロード先に接続できません。ネットワークを確認して、もう一度お試しください。"
        }
        "local server failed to start; the model may not fit in memory" => {
            "ローカルサーバーを起動できませんでした。メモリが足りない可能性があります。"
        }
        "another local runtime job is running" => "ほかのダウンロードが終わるまでお待ちください。",
        message if message.starts_with("no prebuilt server") => {
            "この環境向けのビルド済みサーバーがありません。ENE_HOST_LLAMA_SERVER などの環境変数でサーバーを指定してください。"
        }
        _ => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_failures_read_in_japanese() {
        assert_eq!(explain("download cancelled"), "キャンセルしました。");
        assert_eq!(explain("something new"), "something new");
    }
}
