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
            let cancel_id = row.id.clone();
            let remove_id = row.id.clone();
            let enabled = row.enabled;
            // What this plugin is fetching now, in this row, while it runs.
            let downloading = row.download.describes(&row.id);
            let note = note(row);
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
                                .child(format!("{}  {}", row.name, row.version)),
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
                .when(downloading.is_some(), |this| {
                    // The row holds the handle the download reports through, so
                    // stopping it needs no round trip to the connection.
                    let progress = row.download.clone();
                    this.child(widgets::action_button(
                        format!("desktop-plugin-cancel-{cancel_id}"),
                        "取り消す",
                        ButtonStyle::new(Tone::Soft),
                        cx,
                        move |window, _, cx| {
                            if progress.cancel() {
                                window.say("取得を取り消しています。");
                            }
                            cx.notify();
                        },
                    ))
                })
                .when(row.removable, |this| {
                    let name = format!("{}  {}", row.name, row.version);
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

/// The line under a desktop plugin's name: where it came from, why it cannot
/// run, or what it is fetching right now.
fn note(row: &crate::plugins::Row) -> String {
    let source = if row.bundled {
        "組み込み"
    } else {
        "ユーザー"
    };
    // Why it cannot run, or what it is fetching now.
    let state = row
        .status
        .clone()
        .or_else(|| row.download.describes(&row.id));
    match (row.enabled && !row.active, state) {
        (true, Some(reason)) => format!("{source}・読み込み失敗（{reason}）"),
        (true, None) => format!("{source}・読み込み失敗"),
        (false, Some(reason)) => reason,
        (false, None) => source.to_owned(),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{Row, download};

    fn row(download: download::Progress) -> Row {
        Row {
            id: "computer-use".into(),
            name: "画面操作".into(),
            version: "1.0.0".into(),
            bundled: true,
            enabled: false,
            active: false,
            removable: false,
            status: None,
            to_enable: None,
            download,
        }
    }

    /// While a plugin's programs are being fetched, its own row says so instead
    /// of where it came from.
    #[test]
    fn a_running_download_is_written_in_its_row() {
        let quiet = row(download::Progress::default());
        assert_eq!(note(&quiet), "組み込み");
        let fetching = row(download::Progress::reporting(
            "computer-use",
            "cua-driver",
            8_388_608,
            33_826_261,
        ));
        let text = note(&fetching);
        assert!(text.contains("cua-driver を取得しています"), "{text}");
        assert!(text.contains("8.0 / 32.3 MB"), "{text}");
        // Another plugin's fetch is not this row's business.
        let other = row(download::Progress::reporting("someone-else", "tool", 1, 2));
        assert_eq!(note(&other), "組み込み");
    }

    /// What went wrong outranks nothing at all: a plugin that cannot run says
    /// why, before it says where it came from.
    #[test]
    fn a_plugin_that_cannot_run_says_why() {
        let mut broken = row(download::Progress::default());
        broken.enabled = true;
        assert_eq!(note(&broken), "組み込み・読み込み失敗");
        broken.status = Some("目の前の窓を読めません".into());
        assert_eq!(
            note(&broken),
            "組み込み・読み込み失敗（目の前の窓を読めません）"
        );
    }
}
