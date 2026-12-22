//! Host and desktop plugin management plus the destructive data reset.
//!
//! A plugin that declares settings gets a form generated from those
//! declarations; a bundled plugin can only be switched and configured.

use super::*;
use crate::ui::dropdown::{Choice, Picker};
use crate::ui::widgets::{ButtonStyle, StatusTone};
use gpui::IntoElement;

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
            Some(add_button(
                FolderForm {
                    id: "plugin-add",
                    labels: ("追加", "閉じる"),
                    form: Form::Plugin,
                    hint: "マニフェストが入ったフォルダー",
                },
                if add_open {
                    ButtonStyle::new(Tone::Soft)
                } else {
                    ButtonStyle::new(Tone::Primary).icon(Icon::Plus)
                },
                add_open,
                cx,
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
                        widgets::muted("インストール済みのホストプラグインはありません。", theme)
                            .px(px(16.))
                            .py(px(14.)),
                    )
                })
                .children(
                    settings
                        .data
                        .plugins
                        .iter()
                        .map(|plugin| host_plugin_row(settings, plugin, theme, cx)),
                )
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

/// The one-field form a plugin's folder is picked in, and the button labels
/// that open and close it.
#[derive(Clone, Copy)]
struct FolderForm {
    id: &'static str,
    labels: (&'static str, &'static str),
    form: Form,
    hint: &'static str,
}

/// The add button of a plugin list: opens the folder form, or closes it.
fn add_button(
    folder: FolderForm,
    style: ButtonStyle,
    open: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let FolderForm {
        id,
        labels,
        form,
        hint,
    } = folder;
    widgets::action_button(
        id,
        if open { labels.1 } else { labels.0 },
        style,
        cx,
        move |window, gpui, cx| {
            if window.editor().open_form() == Some(form) {
                window.editor().close_form();
            } else {
                let specs = [FieldSpec::line(hint, String::new())];
                let settings = window.editor();
                settings.open(form, String::new(), specs, gpui, cx);
            }
            cx.notify();
        },
    )
}

fn host_plugin_row(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let form_open = settings.editing(Form::PluginSettings, &plugin.id);
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .v_flex()
        .child(
            widgets::row(
                host_plugin_summary(plugin, theme),
                host_plugin_controls(settings, plugin, theme, cx),
            )
            .px(px(16.))
            .py(px(12.)),
        )
        .when(form_open, |this| {
            this.child(settings_form(settings, plugin, theme, cx))
        })
        .into_any_element()
}

fn host_plugin_summary(plugin: &w::Plugin, theme: &Theme) -> AnyElement {
    let title = if plugin.version.is_empty() {
        plugin.label.clone()
    } else {
        format!("{}  {}", plugin.label, plugin.version)
    };
    div()
        .flex_1()
        .min_w_0()
        .v_flex()
        .gap(px(2.))
        .child(
            div()
                .h_flex()
                .items_center()
                .gap(px(6.))
                .child(widgets::title(title, theme).truncate())
                .when(plugin.bundled, |this| {
                    this.child(StatusTone::Neutral.pill("組み込み", theme))
                }),
        )
        .when(!plugin.capabilities.is_empty(), |this| {
            this.child(widgets::muted(plugin.capabilities.join(" / "), theme).truncate())
        })
        .when(!plugin.description.is_empty(), |this| {
            this.child(widgets::muted(plugin.description.clone(), theme).truncate())
        })
        .when(!plugin.problem.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.amber_fg)
                    .child(plugin.problem.clone()),
            )
        })
        .into_any_element()
}

/// The switch, the settings editor and — unless the plugin ships with the
/// host — the update and delete buttons of one plugin.
fn host_plugin_controls(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = plugin.id.clone();
    let enabled = plugin.enabled;
    let changed = w::PluginChange {
        id: plugin.id.clone(),
        enabled: Some(!enabled),
        ..Default::default()
    };
    let form_open = settings.editing(Form::PluginSettings, &id);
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
        .when(!plugin.settings.is_empty(), |this| {
            let key = id.clone();
            this.child(widgets::action_button(
                format!("plugin-settings-{key}"),
                if form_open { "閉じる" } else { "設定" },
                ButtonStyle::new(if form_open { Tone::Soft } else { Tone::Ghost })
                    .icon(Icon::SlidersVertical),
                cx,
                move |window, gpui, cx| {
                    let settings = window.editor();
                    if settings.editing(Form::PluginSettings, &key) {
                        settings.close_form();
                    } else if let Some(plugin) =
                        settings.data.plugins.iter().find(|p| p.id == key).cloned()
                    {
                        open_settings_form(settings, &plugin, gpui, cx);
                    }
                    cx.notify();
                },
            ))
        })
        .when(!plugin.bundled, |this| {
            let update = id.clone();
            let remove = id.clone();
            let label = plugin.label.clone();
            this.child(widgets::action_button(
                format!("plugin-update-{update}"),
                "更新",
                ButtonStyle::new(Tone::Soft),
                cx,
                move |window, gpui, cx| {
                    let specs = [FieldSpec::line(
                        "新版のマニフェストが入ったフォルダー",
                        String::new(),
                    )];
                    window
                        .editor()
                        .open(Form::Plugin, update.clone(), specs, gpui, cx);
                    cx.notify();
                },
            ))
            .child(widgets::action_button(
                format!("plugin-remove-{remove}"),
                "削除",
                ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                cx,
                move |window, gpui, cx| {
                    window.confirm_action(
                        Confirmation::delete("プラグインを削除しますか？", label.clone()),
                        Action::DeletePlugin(w::Id {
                            id: remove.clone(),
                            ..Default::default()
                        }),
                        gpui,
                        cx,
                    );
                },
            ))
        })
        .into_any_element()
}

/// Opens the shared form for a plugin's declared settings: one field per
/// setting, in the declaration's order, so `save` reads them back by index.
///
/// A choice is held as its field's text, the way the other pickers of the
/// shared forms hold theirs. A saved sensitive value never comes back from
/// the host, so its field starts empty and masked, saying 保存済み in place
/// of the title it cannot show.
fn open_settings_form(
    settings: &mut Settings,
    plugin: &w::Plugin,
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let specs = plugin.settings.iter().map(|setting| {
        if !setting.choices.is_empty() {
            FieldSpec::line(setting.title.clone(), setting.value.clone())
        } else if setting.sensitive {
            let label = if setting.configured {
                "保存済み".to_owned()
            } else {
                setting.title.clone()
            };
            FieldSpec::masked(label, String::new())
        } else {
            FieldSpec::line(setting.title.clone(), setting.value.clone())
        }
    });
    settings.open(Form::PluginSettings, plugin.id.clone(), specs, window, cx);
}

fn settings_form(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let changed = !save::plugin_changes(settings, cx).is_empty();
    let id = plugin.id.clone();
    widgets::inset_section(theme)
        .children(
            plugin
                .settings
                .iter()
                .enumerate()
                .map(|(index, setting)| setting_field(settings, plugin, index, setting, theme, cx)),
        )
        .child(widgets::row(
            div().flex_1().min_w_0().child(widgets::muted(
                "変更した項目だけ保存します。空にした項目は保存済みの値を削除します。",
                theme,
            )),
            widgets::action_button(
                format!("plugin-settings-save-{id}"),
                "保存",
                ButtonStyle::new(Tone::Primary)
                    .icon(Icon::Check)
                    .enabled(changed),
                cx,
                move |window, _, cx| {
                    if let Some(action) = save::save_form(window.editor(), Form::PluginSettings, cx)
                    {
                        window.apply_settings(action, cx);
                    }
                    cx.notify();
                },
            ),
        ))
        .into_any_element()
}

fn setting_field(
    settings: &Settings,
    plugin: &w::Plugin,
    index: usize,
    setting: &w::PluginSetting,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let title = if setting.required {
        format!("{}（必須）", setting.title)
    } else {
        setting.title.clone()
    };
    let cleared = settings.plugin_cleared.contains(&setting.key);
    let control = match settings.fields.get(index).map(|(_, field)| field) {
        // A choice is held as its field's text, like the other pickers of the
        // shared forms.
        Some(field) if !setting.choices.is_empty() => Picker {
            id: format!("plugin-setting-{}-{}", plugin.id, setting.key).into(),
            selected: field.text(cx),
            placeholder: "選んでください",
            choices: setting.choices.iter().cloned().map(Choice::plain).collect(),
            on_select: widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
                window
                    .editor()
                    .set_field_value(index, value.clone(), gpui, cx);
                cx.notify();
            }),
        }
        .into_any_element(),
        // The saved key never comes back: an empty input keeps it, and this
        // button is the explicit clear that removes it.
        Some(FieldInput::Line(input)) if setting.sensitive && setting.configured => {
            let key = setting.key.clone();
            widgets::row(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(input).mask_toggle()),
                widgets::action_button(
                    format!("plugin-setting-clear-{}-{}", plugin.id, setting.key),
                    if cleared {
                        "削除を取り消す"
                    } else {
                        "保存済みを削除"
                    },
                    ButtonStyle::new(if cleared { Tone::Soft } else { Tone::Ghost })
                        .icon(Icon::Trash),
                    cx,
                    move |window, gpui, cx| {
                        let settings = window.editor();
                        if cleared {
                            settings.plugin_cleared.remove(&key);
                        } else {
                            settings.plugin_cleared.insert(key.clone());
                            settings.set_field_value(index, String::new(), gpui, cx);
                        }
                        cx.notify();
                    },
                ),
            )
            .into_any_element()
        }
        Some(FieldInput::Line(input)) if setting.sensitive => {
            Input::new(input).mask_toggle().into_any_element()
        }
        Some(FieldInput::Line(input)) => Input::new(input).into_any_element(),
        _ => div().into_any_element(),
    };
    div()
        .w_full()
        .min_w_0()
        .v_flex()
        .gap(px(4.))
        .child(widgets::labeled_field(title, control, theme))
        .when(!setting.description.is_empty(), |this| {
            this.child(widgets::muted(setting.description.clone(), theme))
        })
        .when(setting.sensitive, |this| {
            this.child(widgets::muted(
                if !setting.configured {
                    "保存済みの値は表示されません。"
                } else if cleared {
                    "保存すると、保存済みの値を削除します。"
                } else {
                    "空欄のまま保存すると、保存済みの値を保持します。"
                },
                theme,
            ))
        })
        .into_any_element()
}

fn client_plugins_header(
    local: &crate::Local,
    add_open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    widgets::fenced_row(
        div()
            .v_flex()
            .child(widgets::title("端末プラグイン", theme))
            .child(widgets::muted(
                format!(
                    "{} 件が有効",
                    local.plugin_rows.iter().filter(|p| p.active).count()
                ),
                theme,
            )),
        add_button(
            FolderForm {
                id: "client-plugin-add",
                labels: ("追加・更新", "閉じる"),
                form: Form::ClientPlugin,
                hint: "マニフェストが入った端末フォルダー",
            },
            ButtonStyle::new(Tone::Ghost).icon(Icon::Plus),
            add_open,
            cx,
        ),
        theme,
    )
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
            let downloading = row.download.describes(&row.id);
            let note = note(row);
            let to_enable = row.to_enable.clone();
            let mut controls = div()
                .h_flex()
                .gap(px(8.))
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
                ));
            if downloading.is_some() {
                // The row holds the handle the download reports through, so
                // stopping it needs no round trip to the connection.
                let progress = row.download.clone();
                controls = controls.child(widgets::action_button(
                    format!("desktop-plugin-cancel-{}", row.id),
                    "取り消す",
                    ButtonStyle::new(Tone::Soft),
                    cx,
                    move |window, _, cx| {
                        if progress.cancel() {
                            window.say("取得を取り消しています。");
                        }
                        cx.notify();
                    },
                ));
            }
            if row.removable {
                let name = format!("{}  {}", row.name, row.version);
                controls = controls.child(widgets::action_button(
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
                            Action::ClientPlugin(crate::plugins::Change::Remove(remove_id.clone())),
                            gpui,
                            cx,
                        );
                    },
                ));
            }
            widgets::fenced_row(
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
                    .child(widgets::muted(note, theme).truncate())
                    .children(to_enable.map(|text| {
                        div()
                            .text_xs()
                            .text_color(theme.ink_placeholder)
                            .child(text)
                    })),
                controls,
                theme,
            )
            .py(px(8.))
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
    widgets::row(
        div()
            .v_flex()
            .child(widgets::title("データ消去", theme).text_color(theme.danger_fg))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.danger_fg)
                    .child("会話・作業履歴、記憶、スキルを初期化します（接続設定は保持）"),
            ),
        widgets::action_button(
            "reset-history",
            "履歴を消去",
            ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
            cx,
            |window, gpui, cx| window.confirm_reset(gpui, cx),
        ),
    )
    .rounded(px(14.))
    .bg(theme.danger_soft)
    .border_1()
    .border_color(theme.danger)
    .px(px(16.))
    .py(px(14.))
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

    /// The line under a desktop plugin's name: where it came from, why it
    /// cannot run, or what it is fetching right now.
    #[test]
    fn the_row_note_says_where_it_came_from_and_why_it_cannot_run() {
        for (enabled, status, expected) in [
            (false, None, "組み込み"),
            (true, None, "組み込み・読み込み失敗"),
            (
                true,
                Some("目の前の窓を読めません"),
                "組み込み・読み込み失敗（目の前の窓を読めません）",
            ),
        ] {
            let mut row = row(download::Progress::default());
            row.enabled = enabled;
            row.status = status.map(str::to_owned);
            assert_eq!(note(&row), expected);
        }

        // A running download is written in its own row, not another plugin's.
        let fetching = row(download::Progress::reporting(
            "computer-use",
            "cua-driver",
            8_388_608,
            33_826_261,
        ));
        let text = note(&fetching);
        assert!(text.contains("cua-driver を取得しています"), "{text}");
        assert!(text.contains("8.0 / 32.3 MB"), "{text}");
        let other = row(download::Progress::reporting("someone-else", "tool", 1, 2));
        assert_eq!(note(&other), "組み込み");
    }
}
