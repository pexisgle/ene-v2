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
    let connection = local_connection(settings).to_owned();
    let update = widgets::action_button(
        "local-update",
        "エンジンを更新",
        Tone::Ghost,
        cx,
        move |window, _, cx| {
            window.apply_settings(
                Action::Install(w::InstallRequest {
                    target: Some(w::ModelRef {
                        connection_id: connection.clone(),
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
