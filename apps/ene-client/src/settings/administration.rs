//! `この端末`: hardware and perception switches, policy rules,
//! plugins and the host target.
//!
//! Every boolean the chapter owns is an animated switch, and the privacy notes
//! spell out exactly what leaves the machine.

use super::*;
use crate::ui::widgets::{ButtonStyle, StatusTone};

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
        .child(policy::card(settings, snapshot, &theme, cx))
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
                    id: "avatar-scale".into(),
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

/// One switch of the capability list: what the person grants, how it reads and
/// where it comes from.
struct Entry<'a> {
    /// The grant the switch gives: the group a capability belongs to, or its
    /// name alone.
    name: &'a str,
    granted: bool,
    title: &'a str,
    source: &'a str,
}

/// The switches a device's declaration makes: one per grant, with what the
/// person reads for it and where it comes from.
///
/// A capability belonging to a group is granted with the group, so one switch
/// stands for its whole group and reads as the group's source rather than as
/// one of its tools.
fn entries(capabilities: &[w::DeviceCapability]) -> Vec<Entry<'_>> {
    let mut entries: Vec<Entry<'_>> = Vec::new();
    for entry in capabilities {
        let Some(capability) = entry.capability.as_option() else {
            continue;
        };
        let grouped = !capability.group.is_empty();
        let name = if grouped {
            capability.group.as_str()
        } else {
            capability.name.as_str()
        };
        if entries.iter().any(|seen| seen.name == name) {
            continue;
        }
        // A group's switch reads as where its tools come from: the first tool's
        // own title would hide every other tool it grants.
        let title = if grouped {
            if capability.source.is_empty() {
                name
            } else {
                capability.source.as_str()
            }
        } else if capability.title.is_empty() {
            capability.name.as_str()
        } else {
            capability.title.as_str()
        };
        entries.push(Entry {
            name,
            granted: entry.granted,
            title,
            source: capability.source.as_str(),
        });
    }
    entries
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
    let capabilities = entries(device.map_or(&[][..], |device| device.capabilities.as_slice()));
    let granted = capabilities.iter().filter(|entry| entry.granted).count();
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
                let groups = by_source(&capabilities);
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
                                    .child((*source).to_owned()),
                            )
                            .children(members.iter().map(|entry| {
                                let id = device.id.clone();
                                let (name, granted, title) =
                                    (entry.name.to_owned(), entry.granted, entry.title.to_owned());
                                widgets::checkbox(
                                    format!("capability-{name}"),
                                    title,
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

/// The capabilities grouped under where they come from. Members keep their
/// input order inside a group, and the groups keep the order their first member
/// appeared, so the list reads the same as the flat one did.
fn by_source<'a>(capabilities: &'a [Entry<'a>]) -> Vec<(&'a str, Vec<&'a Entry<'a>>)> {
    let mut groups: Vec<(&str, Vec<&Entry>)> = Vec::new();
    for entry in capabilities {
        match groups.iter_mut().find(|(seen, _)| *seen == entry.source) {
            Some((_, members)) => members.push(entry),
            None => groups.push((entry.source, vec![entry])),
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(name: &'a str, granted: bool, title: &'a str, source: &'a str) -> Entry<'a> {
        Entry {
            name,
            granted,
            title,
            source,
        }
    }

    /// The list groups by where a capability says it comes from, keeping each
    /// group's members in input order and the groups in the order their first
    /// member appeared.
    #[test]
    fn capabilities_are_grouped_by_their_source() {
        let capabilities = [
            entry("body.look_at", true, "アバターの視線を動かす", "本体"),
            entry(
                "work.grep",
                false,
                "ファイル内の文字を検索する",
                "作業フォルダー",
            ),
            entry("plugin.computer-use", true, "画面操作", "画面操作"),
            entry(
                "work.ls",
                true,
                "フォルダーの中身を一覧する",
                "作業フォルダー",
            ),
            entry("plugin.computer-use.click", false, "click", "画面操作"),
        ];
        let groups = by_source(&capabilities);
        let named: Vec<(&str, Vec<&str>)> = groups
            .iter()
            .map(|(source, members)| {
                (
                    *source,
                    members.iter().map(|entry| entry.name).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("本体", vec!["body.look_at"]),
                ("作業フォルダー", vec!["work.grep", "work.ls"]),
                (
                    "画面操作",
                    vec!["plugin.computer-use", "plugin.computer-use.click"]
                ),
            ]
        );
        // No capabilities, no groups.
        assert!(by_source(&[]).is_empty());
    }
}

/// A grouped capability's switch grants every tool of its group, so it reads as
/// where the tools come from instead of as the first tool it happened to list,
/// and a capability granted on its own reads as its own title.
#[test]
fn a_grouped_capability_reads_as_where_it_comes_from() {
    let tool = |name: &str, group: &str, title: &str, source: &str| w::DeviceCapability {
        capability: Some(w::Capability {
            name: name.into(),
            group: group.into(),
            title: title.into(),
            source: source.into(),
            ..Default::default()
        })
        .into(),
        granted: true,
        ..Default::default()
    };
    let declared = [
        tool("body.look_at", "", "アバターの視線を動かす", "本体"),
        tool("plugin.foo.click", "plugin.foo", "click", "画面操作"),
        tool("plugin.foo.type", "plugin.foo", "type", "画面操作"),
        // A device that names no source leaves the group's own key.
        tool("plugin.bar.wave", "plugin.bar", "wave", ""),
    ];
    let entries = entries(&declared);
    let listed: Vec<(&str, &str, &str)> = entries
        .iter()
        .map(|entry| (entry.name, entry.title, entry.source))
        .collect();
    assert_eq!(
        listed,
        [
            ("body.look_at", "アバターの視線を動かす", "本体"),
            ("plugin.foo", "画面操作", "画面操作"),
            ("plugin.bar", "plugin.bar", ""),
        ],
        "one switch per grant, read as where the group comes from"
    );
}
