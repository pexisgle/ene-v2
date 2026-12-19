//! Host and desktop plugin management plus the destructive data reset.
//!
//! Plugins toggle with animated switches; adding one opens a panel above the
//! list so the new row stays where the user clicked.

use super::*;
use crate::ui::widgets::ButtonStyle;

pub(super) fn plugins_and_danger(
    settings: &Settings,
    local: &crate::Local,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let add_open = settings.open_form() == Some(Form::Plugin);
    let add_client = settings.creating(Form::ClientPlugin);
    div()
        .w_full()
        .v_flex()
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
                    if window.editor().open_form() == Some(Form::Plugin) {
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
                        forms::form_body(settings, Form::Plugin, cx),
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
                        forms::form_body(settings, Form::ClientPlugin, cx),
                    ))
                })
                .children(client_plugins(local, theme, cx)),
        )
        .child(danger_card(theme, cx))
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
            let update_id = id.clone();
            let enabled = plugin.enabled;
            let changed = w::PluginChange {
                id: plugin.id.clone(),
                enabled: Some(!enabled),
                ..Default::default()
            };
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(12.))
                .h_flex()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .v_flex()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink)
                                .truncate()
                                .child(if plugin.version.is_empty() {
                                    label.clone()
                                } else {
                                    format!("{label}  {}", plugin.version)
                                }),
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
                        .when(!plugin.description.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.ink_muted)
                                    .truncate()
                                    .child(plugin.description.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .h_flex()
                        .gap(px(8.))
                        .child(crate::ui::widgets::toggle_switch(
                            format!("plugin-toggle-{id}"),
                            enabled,
                            true,
                            theme,
                            widgets::deferred(cx, move |window, _, cx| {
                                window.apply_settings(Action::PutPlugin(changed.clone()), cx);
                            }),
                        ))
                        .child(widgets::action_button(
                            format!("plugin-update-{id}"),
                            "更新",
                            ButtonStyle::new(Tone::Soft),
                            cx,
                            move |window, gpui, cx| {
                                open_update(window, gpui, cx, update_id.clone());
                                cx.notify();
                            },
                        ))
                        .child(widgets::action_button(
                            format!("plugin-remove-{id}"),
                            "削除",
                            ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                            cx,
                            move |window, gpui, cx| {
                                window.confirm_action(
                                    Confirmation::delete(
                                        "プラグインを削除しますか？",
                                        label.clone(),
                                    ),
                                    Action::DeletePlugin(w::Id {
                                        id: id.clone(),
                                        ..Default::default()
                                    }),
                                    gpui,
                                    cx,
                                );
                            },
                        )),
                )
                .into_any_element()
        })
        .collect()
}

fn open_update(window: &mut Window, gpui: &mut GpuiWindow, cx: &mut Context<Window>, id: String) {
    let specs = [FieldSpec::line(
        "新版のマニフェストが入ったフォルダー",
        String::new(),
    )];
    window.editor().open(Form::Plugin, id, specs, gpui, cx);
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
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .v_flex()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("端末プラグイン"),
                )
                .child(div().text_xs().text_color(theme.ink_muted).child(format!(
                    "{} 件が有効",
                    local.plugin_rows.iter().filter(|p| p.active).count()
                ))),
        )
        .child(widgets::action_button(
            "client-plugin-add",
            if add_open {
                "閉じる"
            } else {
                "追加・更新"
            },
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
        .plugin_rows
        .iter()
        .map(|row| {
            let id = row.id.clone();
            let remove_id = row.id.clone();
            let enabled = row.enabled;
            let source = if row.bundled {
                "組み込み"
            } else {
                "ユーザー"
            };
            let name = format!("{}  {}", row.name, row.version);
            // Why it cannot run, or what it is fetching now.
            let state = row
                .status
                .clone()
                .or_else(|| row.download.describes(&row.id));
            let note = match (row.enabled && !row.active, state) {
                (true, Some(reason)) => format!("{source}・読み込み失敗（{reason}）"),
                (true, None) => format!("{source}・読み込み失敗"),
                (false, Some(reason)) => reason,
                (false, None) => source.to_owned(),
            };
            // What turning it on does here, shown before anything is fetched.
            let to_enable = row.to_enable.clone();
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(8.))
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .v_flex()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.ink)
                                .truncate()
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.ink_muted)
                                .truncate()
                                .child(note),
                        )
                        .children(to_enable.map(|text| {
                            div()
                                .text_xs()
                                .text_color(theme.ink_placeholder)
                                .child(text)
                        })),
                )
                .child(crate::ui::widgets::toggle_switch(
                    format!("desktop-plugin-toggle-{id}"),
                    enabled,
                    true,
                    theme,
                    widgets::deferred(cx, move |window, _, cx| {
                        window.apply_settings(
                            Action::ClientPlugin(crate::plugins::Change::Enable(
                                id.clone(),
                                !enabled,
                            )),
                            cx,
                        );
                    }),
                ))
                .when(row.removable, |this| {
                    this.child(widgets::action_button(
                        format!("desktop-plugin-remove-{remove_id}"),
                        "登録解除",
                        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                        cx,
                        move |window, gpui, cx| {
                            window.confirm_action(
                                Confirmation::delete(
                                    "追加した端末プラグインの登録を解除しますか？",
                                    name.clone(),
                                ),
                                Action::ClientPlugin(crate::plugins::Change::Remove(
                                    remove_id.clone(),
                                )),
                                gpui,
                                cx,
                            );
                        },
                    ))
                })
                .into_any_element()
        })
        .collect()
}

fn danger_card(theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .rounded(px(14.))
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .px(px(16.))
        .py(px(14.))
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .v_flex()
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
                        .child("会話・作業履歴、記憶、スキルを初期化します（接続設定は保持）"),
                ),
        )
        .child(widgets::action_button(
            "reset-history",
            "履歴を消去",
            ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
            cx,
            |window, gpui, cx| window.confirm_reset(gpui, cx),
        ))
        .into_any_element()
}
