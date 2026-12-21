//! `この端末`: hardware and perception switches, policy rules,
//! plugins and the host target.
//!
//! Every boolean the chapter owns is an animated switch, and the privacy notes
//! spell out exactly what leaves the machine.

use super::*;
use crate::{
    plugins::Row,
    ui::widgets::{ButtonStyle, StatusTone},
};

pub(super) fn device_chapter(
    settings: &Settings,
    voice: &crate::sound::VoiceDiagnostics,
    snapshot: &w::Snapshot,
    studio: Studio<'_>,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let header = widgets::chapter_header(
        "この端末",
        "見守り・画面操作・音声と、ツール実行の許可ルールをここで決めます。",
        &theme,
    );
    let active = studio.active(snapshot);
    div()
        .w_full()
        .v_flex()
        .gap(px(16.))
        .child(header)
        .child(hardware_card(
            snapshot,
            studio,
            active,
            settings.panels.capabilities,
            &theme,
            cx,
        ))
        .child(settings.voice.card(voice, studio.local.vad, &theme, cx))
        .child(policy::card(settings, studio.local, &theme, cx))
        .child(plugins_section::plugins_and_danger(
            settings,
            studio.local,
            &theme,
            cx,
        ))
        .into_element()
}

/// Switches, avatar controls, workspace folder and declared capabilities.
fn hardware_card(
    snapshot: &w::Snapshot,
    studio: Studio<'_>,
    active: bool,
    capabilities_open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let local = studio.local;
    let version = snapshot.host_version.clone();
    let link = if !studio.connected {
        StatusTone::Warn.pill("未接続", theme)
    } else if version.is_empty() {
        StatusTone::Ok.pill("接続中", theme)
    } else {
        StatusTone::Ok.pill(format!("接続中 (v{version})"), theme)
    };
    let activation = if !studio.connected {
        widgets::action_button(
            "device-host-settings",
            "ホスト接続を開く",
            Tone::Soft,
            cx,
            |window, _, cx| {
                window.show_connections(ConnectionPage::Host);
                cx.notify();
            },
        )
    } else if active {
        StatusTone::Ok.pill("この端末で対話中", theme)
    } else {
        let target = studio.companion_id.to_owned();
        widgets::action_button(
            "dev-activate-this",
            "この端末に切り替える",
            ButtonStyle::new(Tone::Primary)
                .icon(Icon::Check)
                .enabled(!target.is_empty()),
            cx,
            move |window, _, cx| window.apply_settings(Action::Activate(target.clone()), cx),
        )
    };
    widgets::card(theme)
        .child(widgets::row_frame(
            false,
            "対話の担当端末",
            Some(link),
            activation,
            theme,
        ))
        .child(eyes_row(local, studio.watch_available, theme, cx))
        .child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .text_xs()
                .text_color(theme.ink_muted)
                .child(if crate::computer::automatic_capture_available() {
                    "オンの間、活動情報をモデルの提供元に送ります。画像対応モデルには画面の画像も送ります。"
                } else {
                    "オンの間、ウィンドウと活動情報を、設定されたモデルの提供元に送ります。"
                }),
        )
        .child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .text_xs()
                .text_color(theme.ink_muted)
                .child(
                    "画面の取得と操作は「プラグイン」の「画面操作」をオンにすると使えます。画面は作業モデルの提供元へ送ります。",
                ),
        )
        .child(speaker_row(local, theme, cx))
        .child(pod_row(studio.pod_visible, theme, cx))
        .when(studio.managed, |card| {
            card.child(host_exit_row(local.stop_host_on_exit, theme, cx))
        })
        .child(avatar_block(local, theme, cx))
        .child(workspace_row(local, theme, cx))
        .child(capabilities_block(
            snapshot,
            studio.local,
            capabilities_open,
            theme,
            cx,
        ))
        .into_any_element()
}

fn eyes_row(
    local: &crate::Local,
    available: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let eyes = local.eyes;
    switch_row(
        "dev-eyes-toggle",
        "目の見守り",
        Switch {
            on: eyes,
            enabled: available || eyes,
            status: if eyes { "活動を評価" } else { "オフ" },
            off_dot: false,
        },
        widgets::deferred(cx, move |window, _, cx| {
            window.set_device_access(Some(!eyes), cx);
        }),
        theme,
    )
}

fn speaker_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    switch_row(
        "dev-speaker-toggle",
        "読み上げ",
        Switch {
            on: local.speaker,
            enabled: true,
            status: if local.speaker { "有効" } else { "消音" },
            off_dot: false,
        },
        widgets::deferred(cx, |window, _, cx| window.toggle_speaker_with(cx)),
        theme,
    )
}

fn pod_row(on: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    switch_row(
        "dev-pod-toggle",
        "対話ポッド表示",
        Switch {
            on,
            enabled: true,
            status: if on { "表示中" } else { "非表示" },
            off_dot: true,
        },
        widgets::deferred(cx, |window, _, cx| window.toggle_pod(cx)),
        theme,
    )
}

fn host_exit_row(on: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    switch_row(
        "dev-host-exit-toggle",
        "自動起動したホストも一緒に終了",
        Switch {
            on,
            enabled: true,
            status: if on {
                "一緒に終了"
            } else {
                "稼働を続ける"
            },
            off_dot: false,
        },
        widgets::deferred(cx, move |window, _, cx| {
            window.set_stop_host_on_exit(!on, cx);
        }),
        theme,
    )
}

#[derive(Clone, Copy)]
struct Switch {
    on: bool,
    enabled: bool,
    status: &'static str,
    off_dot: bool,
}

fn switch_row(
    id: &'static str,
    title: &'static str,
    switch: Switch,
    on_click: impl Fn(&mut GpuiWindow, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    use crate::ui::widgets::toggle_switch;

    let tone = if switch.on {
        StatusTone::Ok
    } else if switch.off_dot {
        StatusTone::Idle
    } else {
        StatusTone::Neutral
    };
    widgets::row_frame(
        true,
        title,
        Some(tone.pill(switch.status, theme)),
        toggle_switch(id, switch.on, switch.enabled, theme, on_click),
        theme,
    )
}

fn avatar_block(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let scale = local.avatar.default;
    let choices = [75, 100, 125, 150]
        .into_iter()
        .map(|percent| Choice::plain(format!("{percent}%")))
        .collect();
    let select = widgets::deferred_value(cx, |window, value: &String, _, cx| {
        if let Ok(percent) = value.trim_end_matches('%').parse::<f32>() {
            window.apply_settings(Action::AvatarScale(None, percent), cx);
        }
    });
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(14.))
        .v_flex()
        .gap(px(10.))
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("アバター表示"),
                )
                .child(widgets::action_button(
                    "avatar-center",
                    "位置を戻す",
                    ButtonStyle::new(Tone::Ghost).icon(Icon::Crosshair),
                    cx,
                    |window, _, _| window.center_avatar(),
                )),
        )
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink_muted)
                        .child("表示倍率"),
                )
                .child(div().w(px(106.)).child(Picker {
                    id: "avatar-scale",
                    selected: format!("{scale}%"),
                    placeholder: "表示倍率",
                    choices,
                    on_select: select,
                })),
        )
        .into_any_element()
}

fn workspace_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let label = local.workspace.as_ref().map_or_else(
        || "作業フォルダー: 未設定".to_owned(),
        |path| format!("作業フォルダー: {}", path.display()),
    );
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(14.))
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(label),
        )
        .child(widgets::action_button(
            "workspace",
            "フォルダーを選ぶ",
            ButtonStyle::new(Tone::Ghost).icon(Icon::Folder),
            cx,
            |window, _, cx| window.choose_workspace(cx),
        ))
        .into_any_element()
}

fn capabilities_block(
    snapshot: &w::Snapshot,
    local: &crate::Local,
    open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    // The device this desktop is registered as, when the snapshot knows it.
    let device = snapshot.devices.iter().find(|device| device.id == local.id);
    // One switch per group: a plugin's tools are granted together.
    let mut capabilities: Vec<(String, bool)> = Vec::new();
    for entry in device.map_or(&[][..], |device| device.capabilities.as_slice()) {
        let capability = entry.capability.as_option();
        let key = capability.map_or("", |capability| {
            if capability.group.is_empty() {
                &capability.name
            } else {
                &capability.group
            }
        });
        if !capabilities.iter().any(|(seen, _)| seen == key) {
            capabilities.push((key.to_owned(), entry.granted));
        }
    }
    let granted = capabilities.iter().filter(|(_, granted)| *granted).count();
    let summary = if capabilities.is_empty() {
        "登録なし".to_owned()
    } else {
        format!("{granted} / {} 件を許可", capabilities.len())
    };
    widgets::inset_section(theme)
        .child(
            div()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .v_flex()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("この端末の公開機能"),
                        )
                        .child(div().text_xs().text_color(theme.ink_muted).child(summary)),
                )
                .when(!capabilities.is_empty(), |row| {
                    row.child(widgets::disclosure_row(
                        "show-capabilities",
                        "許可を編集",
                        open,
                        theme,
                        widgets::deferred(cx, move |window, _, cx| {
                            window.editor().panels.capabilities = !open;
                            cx.notify();
                        }),
                    ))
                }),
        )
        .when_some(
            device.filter(|_| open && !capabilities.is_empty()),
            |body, device| {
                let names = capabilities
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                let groups = group_capabilities(&names, &local.plugin_rows);
                body.child(widgets::checklist("capability-list").children(
                    groups.iter().enumerate().map(|(index, (source, members))| {
                        div()
                            .w_full()
                            .v_flex()
                            .gap(px(2.))
                            .when(index > 0, |this| this.pt(px(8.)))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(theme.ink_muted)
                                    .child(source.clone()),
                            )
                            .children(members.iter().map(|name| {
                                let id = device.id.clone();
                                let name = name.clone();
                                let granted = capabilities
                                    .iter()
                                    .find(|entry| entry.0 == name)
                                    .is_some_and(|(_, granted)| *granted);
                                widgets::checkbox(
                                    format!("capability-{name}"),
                                    capability_label(&name, &local.plugin_rows),
                                    granted,
                                    widgets::deferred(cx, move |window, _, cx| {
                                        window.apply_settings(
                                            Action::Grant(w::CapabilityGrant {
                                                device_id: id.clone(),
                                                name: name.clone(),
                                                granted: !granted,
                                                ..Default::default()
                                            }),
                                            cx,
                                        );
                                    }),
                                )
                            }))
                    }),
                ))
            },
        )
        .into_any_element()
}

/// The source a capability name is listed under: its first dot-separated
/// segment, and for a `plugin.<id>.…` name the plugin the id belongs to — by
/// the display name the plugin rows carry, or the id itself when this desktop
/// does not list the plugin.
fn capability_source(name: &str, plugins: &[Row]) -> String {
    let mut segments = name.split('.');
    let first = segments.next().unwrap_or(name);
    if first != "plugin" {
        return first.to_owned();
    }
    let Some(id) = segments.next().filter(|id| !id.is_empty()) else {
        return first.to_owned();
    };
    plugins
        .iter()
        .find(|plugin| plugin.id == id)
        .map_or_else(|| id.to_owned(), |plugin| plugin.name.clone())
}

/// The capability names grouped under their source. Members keep their input
/// order inside a group, and the groups keep the order their first member
/// appeared, so the list reads the same as the flat one did.
fn group_capabilities(names: &[String], plugins: &[Row]) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for name in names {
        let source = capability_source(name, plugins);
        match groups.iter_mut().find(|(seen, _)| *seen == source) {
            Some((_, members)) => members.push(name.clone()),
            None => groups.push((source, vec![name.clone()])),
        }
    }
    groups
}

pub(crate) fn capability_label(name: &str, plugins: &[Row]) -> String {
    let label = match name {
        "work.read" => "ファイルを読む",
        "work.write" => "ファイルを作成・上書きする",
        "work.edit" => "ファイルの一部を書き換える",
        "work.grep" => "ファイル内の文字を検索する",
        "work.find" => "ファイルを名前で探す",
        "work.ls" => "フォルダーの中身を一覧する",
        "work.bash" | "work.powershell" => "作業フォルダーでコマンドを実行する",
        "body.look_at" => "アバターの視線を動かす",
        "body.expression" => "アバターの表情を変える",
        "body.perch" => "アバターの位置と姿勢を変える",
        "body.motion" => "アバターのモーションを再生する",
        _ => match plugin_tool(name, plugins) {
            Some(label) => return format!("{label}（{name}）"),
            None => return name.to_owned(),
        },
    };
    format!("{label}（{name}）")
}

/// A plugin's tool as the person knows it: the plugin by the name its manifest
/// gives, then the tool it offers. A plugin alone is the group one switch
/// grants.
///
/// A plugin id is lowercase letters, digits and hyphens (its `plugin.json`), so
/// the id ends at the first dot after `plugin.` and the tool name is the rest.
/// A plugin this desktop does not list keeps its id.
fn plugin_tool(name: &str, plugins: &[Row]) -> Option<String> {
    let rest = name
        .strip_prefix("plugin.")
        .filter(|rest| !rest.is_empty())?;
    let (id, tool) = rest.split_once('.').unwrap_or((rest, ""));
    let plugin = plugins
        .iter()
        .find(|plugin| plugin.id == id)
        .map_or(id, |plugin| plugin.name.as_str());
    Some(match tool {
        "" => plugin.to_owned(),
        tool => format!("{plugin}：{tool}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::download;

    fn plugin(id: &str, name: &str) -> Row {
        Row {
            id: id.into(),
            name: name.into(),
            version: "1.0.0".into(),
            bundled: true,
            enabled: true,
            active: true,
            removable: false,
            status: None,
            to_enable: None,
            download: download::Progress::default(),
        }
    }

    /// A capability reads as what it does and the name the host knows it by.
    #[test]
    fn a_capability_is_named_after_what_it_does() {
        assert_eq!(
            capability_label("work.grep", &[]),
            "ファイル内の文字を検索する（work.grep）"
        );
        // A name nothing describes keeps itself.
        assert_eq!(capability_label("eye.watch", &[]), "eye.watch");
    }

    /// A plugin's tool is named after the plugin manifest, not the id the
    /// capability is written with.
    #[test]
    fn a_plugins_tool_is_named_after_its_manifest() {
        let plugins = [plugin("computer-use", "画面操作")];
        assert_eq!(
            capability_label("plugin.computer-use.click", &plugins),
            "画面操作：click（plugin.computer-use.click）"
        );
        // The tool is everything after the id, dots included: only the id is
        // held to letters, digits and hyphens.
        assert_eq!(
            capability_label("plugin.computer-use.click.now", &plugins),
            "画面操作：click.now（plugin.computer-use.click.now）"
        );
        // The group a switch grants holds no tool.
        assert_eq!(
            capability_label("plugin.computer-use", &plugins),
            "画面操作（plugin.computer-use）"
        );
        // A plugin this desktop does not list keeps its id.
        assert_eq!(
            capability_label("plugin.elsewhere.click", &plugins),
            "elsewhere：click（plugin.elsewhere.click）"
        );
    }

    /// The source of a name is its first dot-separated segment; a plugin name
    /// belongs to the plugin its id names, by display name when listed.
    #[test]
    fn a_capability_belongs_to_its_first_segment() {
        let plugins = [plugin("computer-use", "画面操作")];
        assert_eq!(capability_source("work.grep", &plugins), "work");
        assert_eq!(capability_source("body.look_at", &plugins), "body");
        // A name with no dot is its own source.
        assert_eq!(capability_source("web_search", &plugins), "web_search");
        assert_eq!(
            capability_source("plugin.computer-use.click", &plugins),
            "画面操作"
        );
        assert_eq!(
            capability_source("plugin.computer-use", &plugins),
            "画面操作"
        );
        // A plugin this desktop does not list keeps its id.
        assert_eq!(
            capability_source("plugin.elsewhere.click", &plugins),
            "elsewhere"
        );
        // A bare `plugin` name has no id to resolve.
        assert_eq!(capability_source("plugin", &plugins), "plugin");
    }

    /// The list groups by source, keeping each group's members in input order
    /// and the groups in the order their first member appeared.
    #[test]
    fn capabilities_are_grouped_by_their_source() {
        let plugins = [plugin("computer-use", "画面操作")];
        let names = [
            "body.look_at".to_owned(),
            "work.grep".to_owned(),
            "plugin.computer-use".to_owned(),
            "work.ls".to_owned(),
            "plugin.computer-use.click".to_owned(),
        ];
        assert_eq!(
            group_capabilities(&names, &plugins),
            vec![
                ("body".to_owned(), vec!["body.look_at".to_owned()]),
                (
                    "work".to_owned(),
                    vec!["work.grep".to_owned(), "work.ls".to_owned()]
                ),
                (
                    "画面操作".to_owned(),
                    vec![
                        "plugin.computer-use".to_owned(),
                        "plugin.computer-use.click".to_owned()
                    ]
                ),
            ]
        );
        // No names, no groups.
        assert_eq!(group_capabilities(&[], &plugins), Vec::new());
    }
}
