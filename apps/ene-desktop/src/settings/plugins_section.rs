//! Host and client (Wasm) plugin management plus the destructive data reset.
//!
//! Plugins toggle with animated switches; adding one opens a panel above the
//! list so the new row stays where the user clicked.

use super::*;
use crate::ui::widgets::ButtonStyle;

pub(super) fn plugins_and_danger(
    settings: &Settings,
    local: &crate::Local,
    managed: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let add_open = settings.creating(Form::Plugin);
    let add_client = settings.creating(Form::ClientPlugin);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(widgets::section_heading(
            "プラグイン管理",
            Some(widgets::action_button(
                "plugin-add",
                if add_open { "閉じる" } else { "追加" },
                {
                    let style = ButtonStyle::new(if add_open { Tone::Soft } else { Tone::Primary });
                    if add_open {
                        style
                    } else {
                        style.icon(Icon::Plus)
                    }
                },
                cx,
                move |window, gpui, cx| {
                    if window.editor().creating(Form::Plugin) {
                        window.editor().close_form();
                    } else {
                        let specs = [FieldSpec::line(
                            "マニフェストが入ったフォルダー",
                            String::new(),
                        )];
                        let settings = window.editor();
                        settings.open(Form::Plugin, String::new(), specs, gpui, cx);
                    }
                    cx.notify();
                },
            )),
            theme,
        ))
        .child(
            widgets::card(theme)
                .when(add_open, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, cx),
                    ))
                })
                .when(settings.data.plugins.is_empty(), |this| {
                    this.child(
                        div()
                            .px(px(16.))
                            .py(px(14.))
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child("インストール済みのホストプラグインはありません。"),
                    )
                })
                .children(host_plugins(settings, theme, cx))
                .child(client_plugins_header(local, add_client, theme, cx))
                .when(add_client, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, cx),
                    ))
                })
                .children(client_plugins(local, theme, cx)),
        )
        .child(danger_card(managed, theme, cx))
        .into_any_element()
}

fn host_plugins(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    settings
        .data
        .plugins
        .iter()
        .map(|plugin| {
            let id = plugin.id.clone();
            let label = plugin.label.clone();
            let revision = plugin.revision;
            let enabled = plugin.enabled;
            let mut changed = plugin.clone();
            changed.enabled = !enabled;
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(12.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink)
                                .truncate()
                                .child(label.clone()),
                        )
                        .when(!plugin.capabilities.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.ink_muted)
                                    .truncate()
                                    .child(plugin.capabilities.join(" / ")),
                            )
                        })
                        .when(!plugin.destinations.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.ink_muted)
                                    .truncate()
                                    .child(plugin.destinations.join(" / ")),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(crate::ui::widgets::toggle_switch(
                            format!("plugin-toggle-{id}"),
                            enabled,
                            true,
                            theme,
                            widgets::deferred(cx, {
                                let changed = changed.clone();
                                move |window, _, cx| {
                                    window.apply_settings(
                                        Action::PutPlugin(w::PluginChange {
                                            plugin: Some(changed.clone()).into(),
                                            mutation: mutation(revision),
                                            ..Default::default()
                                        }),
                                        cx,
                                    );
                                }
                            }),
                        ))
                        .child(widgets::action_button(
                            format!("plugin-remove-{id}"),
                            "削除",
                            ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                            cx,
                            {
                                let label = label.clone();
                                move |window, gpui, cx| {
                                    let title = format!("プラグイン「{label}」を削除しますか？");
                                    window.confirm_action(
                                        (&title, None, "削除"),
                                        Action::DeletePlugin(w::DeleteRequest {
                                            id: id.clone(),
                                            mutation: mutation(revision),
                                            ..Default::default()
                                        }),
                                        gpui,
                                        cx,
                                    );
                                }
                            },
                        )),
                )
                .into_any_element()
        })
        .collect()
}

fn client_plugins_header(
    local: &crate::Local,
    add_open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("端末プラグイン（Wasm）"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(format!("{} 件を読み込み中", local.plugins.len())),
                ),
        )
        .child(widgets::action_button(
            "client-plugin-add",
            if add_open { "閉じる" } else { "追加" },
            ButtonStyle::new(Tone::Ghost).icon(Icon::Plus),
            cx,
            move |window, gpui, cx| {
                if window.editor().creating(Form::ClientPlugin) {
                    window.editor().close_form();
                } else {
                    let specs = [FieldSpec::line(
                        "マニフェストが入った端末フォルダー",
                        String::new(),
                    )];
                    let settings = window.editor();
                    settings.open(Form::ClientPlugin, String::new(), specs, gpui, cx);
                }
                cx.notify();
            },
        ))
        .into_any_element()
}

fn client_plugins(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    local
        .plugins
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, path)| {
            let display = path.display().to_string();
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .truncate()
                        .child(display.clone()),
                )
                .child(widgets::action_button(
                    format!("desktop-plugin-remove-{index}"),
                    "削除",
                    ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                    cx,
                    {
                        let display = display.clone();
                        move |window, gpui, cx| {
                            let title = format!("端末プラグイン「{display}」を削除しますか？");
                            window.confirm_action(
                                (&title, None, "削除"),
                                Action::ClientPlugin {
                                    path: path.clone(),
                                    enabled: false,
                                },
                                gpui,
                                cx,
                            );
                        }
                    },
                ))
                .into_any_element()
        })
        .collect()
}

fn danger_card(managed: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .rounded(px(14.))
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .px(px(16.))
        .py(px(14.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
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
        .child(widgets::action_button(
            "reset-history",
            "履歴を消去",
            ButtonStyle::new(Tone::Danger)
                .icon(Icon::Trash)
                .enabled(managed),
            cx,
            |window, gpui, cx| window.confirm_reset(gpui, cx),
        ))
        .into_any_element()
}
