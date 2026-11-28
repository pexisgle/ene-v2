use super::*;

pub(super) fn plugins_and_danger(
    settings: &Settings,
    local: &crate::Local,
    managed: bool,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let plugins = settings.data.plugins.iter().cloned().map(|plugin| {
        let mut changed = plugin.clone();
        changed.enabled = !changed.enabled;
        let revision = plugin.revision;
        let label = plugin.label.clone();
        let id = plugin.id.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg_blush)
            .p_3()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(plugin.label),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child(if plugin.enabled { "有効" } else { "無効" }),
                    ),
            )
            .when(!plugin.capabilities.is_empty(), |card| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(plugin.capabilities.join(" / ")),
                )
            })
            .when(!plugin.destinations.is_empty(), |card| {
                card.child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(plugin.destinations.join(" / ")),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .mt_1()
                    .child(action(
                        format!("{id}-switch"),
                        if changed.enabled {
                            "有効にする"
                        } else {
                            "無効にする"
                        },
                        Action::PutPlugin(w::PluginChange {
                            plugin: Some(changed).into(),
                            mutation: mutation(revision),
                            ..Default::default()
                        }),
                        cx,
                    ))
                    .child(
                        Button::new(format!("{id}-remove"))
                            .label("削除")
                            .danger()
                            .on_click(cx.listener(move |owner, _, window, cx| {
                                let title = format!("プラグイン「{label}」を削除しますか？");
                                owner.confirm_action(
                                    (&title, None, "削除"),
                                    Action::DeletePlugin(w::DeleteRequest {
                                        id: id.clone(),
                                        mutation: mutation(revision),
                                        ..Default::default()
                                    }),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
    });

    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .p_4()
                .rounded_xl()
                .bg(theme.bg_surface)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(section(
                    "ホストプラグイン",
                    Button::new("plugin-add")
                        .label("追加")
                        .primary()
                        .on_click(cx.listener(|window, _, w, cx| {
                            window.editor().open(
                                Form::Plugin,
                                [FieldSpec::line(
                                    "マニフェストが入ったフォルダー",
                                    String::new(),
                                )],
                                w,
                                cx,
                            );
                            cx.notify();
                        })),
                ))
                .children(plugins)
                .child(section(
                    "端末プラグイン",
                    Button::new("client-plugin-add")
                        .label("追加")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.editor().open(
                                Form::ClientPlugin,
                                [FieldSpec::line(
                                    "マニフェストが入った端末フォルダー",
                                    String::new(),
                                )],
                                window,
                                cx,
                            );
                            cx.notify();
                        })),
                ))
                .children(
                    local
                        .plugins
                        .iter()
                        .cloned()
                        .enumerate()
                        .map(|(index, path)| {
                            let display = path.display().to_string();
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(div().text_xs().child(display.clone()))
                                .child(
                                    Button::new(format!("desktop-plugin-remove-{index}"))
                                        .label("削除")
                                        .danger()
                                        .on_click(cx.listener(move |owner, _, window, cx| {
                                            let title = format!(
                                                "端末プラグイン「{display}」を削除しますか？"
                                            );
                                            owner.confirm_action(
                                                (&title, None, "削除"),
                                                Action::ClientPlugin {
                                                    path: path.clone(),
                                                    enabled: false,
                                                },
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                        }),
                ),
        )
        .child(
            div()
                .p_4()
                .rounded_xl()
                .bg(theme.danger_soft)
                .border_1()
                .border_color(theme.danger)
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.danger_fg)
                                .child("データ消去"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.danger_fg)
                                .child("会話・作業履歴と記憶を初期化します（接続設定は保持）"),
                        ),
                )
                .child(
                    Button::new("reset-history")
                        .label("履歴を消去")
                        .danger()
                        .disabled(!managed)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_reset(window, cx)),
                        ),
                ),
        )
}
