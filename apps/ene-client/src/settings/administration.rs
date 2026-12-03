//! `この端末`: hardware and perception switches, policy rules, audit trail,
//! plugins and the host target.
//!
//! Every boolean the chapter owns is an animated switch, and the privacy notes
//! spell out exactly what leaves the machine.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The device this desktop is registered as, when the snapshot knows it.
fn this_device<'a>(snapshot: &'a w::Snapshot, id: &str) -> Option<&'a w::Device> {
    snapshot.devices.iter().find(|device| device.id == id)
}

pub(super) fn device_chapter(
    settings: &Settings,
    snapshot: &w::Snapshot,
    studio: Studio<'_>,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let header = widgets::chapter_header(
        "この端末",
        "見守り・画面操作・読み上げと、ツール実行の許可ルールをここで決めます。",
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
        .child(policy::card(settings, &theme, cx))
        .child(policy::audit(settings, &theme, cx))
        .child(plugins_section::plugins_and_danger(
            settings,
            studio.local,
            studio.managed,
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
        crate::ui::widgets::StatusTone::Warn.pill("未接続", theme)
    } else if version.is_empty() {
        crate::ui::widgets::status_pill("接続中", Some(theme.mint), theme.mint_soft, theme.mint_fg)
    } else {
        crate::ui::widgets::status_pill(
            format!("接続中 (v{version})"),
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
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
        crate::ui::widgets::status_pill(
            "この端末で対話中",
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
    } else {
        let target = studio.companion_id.to_owned();
        widgets::action_button(
            "dev-activate-this",
            "この端末に切り替える",
            ButtonStyle::new(Tone::Primary)
                .icon(Icon::Check)
                .enabled(!target.is_empty()),
            cx,
            move |window, _, cx| {
                if target.is_empty() {
                    return;
                }
                window.apply_settings(Action::Activate(target.clone()), cx);
            },
        )
    };
    let mut card = widgets::card(theme)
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
        );
    if crate::computer::available() {
        card = card
            .child(input_row(local, theme, cx))
            .child(
                div()
                    .px(px(16.))
                    .pb(px(12.))
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(
                        "オンの間、手はこの端末のアプリを操作できます。作業で取得した画面は作業モデルの提供元へ送ります。",
                    ),
            );
    }
    card.child(speaker_row(local, theme, cx))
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
            window.set_device_access(Some(!eyes), None, cx);
        }),
        theme,
    )
}

fn input_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let input = local.input;
    switch_row(
        "dev-computer-use",
        if crate::computer::portal_session() {
            "共有ポータルでの画面取得"
        } else {
            "画面取得と操作"
        },
        Switch {
            on: input,
            enabled: true,
            status: if input { "許可中" } else { "停止中" },
            off_dot: false,
        },
        widgets::deferred(cx, move |window, _, cx| {
            window.set_device_access(None, Some(!input), cx);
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
    use crate::ui::widgets::{status_pill, toggle_switch};

    let (dot, bg, fg) = if switch.on {
        (Some(theme.mint), theme.mint_soft, theme.mint_fg)
    } else {
        (
            switch.off_dot.then_some(theme.ink_placeholder),
            theme.bg_blush,
            theme.ink_muted,
        )
    };
    widgets::row_frame(
        true,
        title,
        Some(status_pill(switch.status, dot, bg, fg)),
        toggle_switch(id, switch.on, switch.enabled, theme, on_click),
        theme,
    )
}

fn avatar_block(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let scale = local.avatar_scale;
    let choices = [75, 100, 125, 150]
        .into_iter()
        .map(|percent| Choice::plain(format!("{percent}%")))
        .collect();
    let select = widgets::deferred_value(cx, |window, value: &String, _, cx| {
        if let Ok(percent) = value.trim_end_matches('%').parse::<f32>() {
            window.apply_settings(Action::AvatarScale(percent), cx);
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
    let device = this_device(snapshot, &local.id);
    let capabilities = device.map_or(&[][..], |device| device.declared_capabilities.as_slice());
    let granted = device.map_or(0, |device| {
        capabilities
            .iter()
            .filter(|capability| device.granted_names.contains(&capability.name))
            .count()
    });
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
                body.child(
                    widgets::checklist("capability-list").children(capabilities.iter().map(
                        |capability| {
                            let id = device.id.clone();
                            let name = capability.name.clone();
                            let revision = device.grants_revision;
                            let granted = device.granted_names.contains(&name);
                            let mut names = device.granted_names.clone();
                            if granted {
                                names.retain(|current| current != &name);
                            } else {
                                names.push(name.clone());
                            }
                            widgets::checkbox(
                                format!("capability-{name}"),
                                capability_label(&name),
                                granted,
                                widgets::deferred(cx, move |window, _, cx| {
                                    window.apply_settings(
                                        Action::DeviceCapabilities(w::DeviceCapabilityChange {
                                            mutation: mutation(revision),
                                            device_id: id.clone(),
                                            names: names.clone(),
                                            ..Default::default()
                                        }),
                                        cx,
                                    );
                                }),
                            )
                        },
                    )),
                )
            },
        )
        .into_any_element()
}

fn capability_label(name: &str) -> String {
    let label = match name {
        "work.read" => "ファイルを読む",
        "work.write" => "ファイルを作成・上書きする",
        "work.edit" => "ファイルの一部を書き換える",
        "work.grep" => "ファイル内の文字を検索する",
        "work.find" => "ファイルを名前で探す",
        "work.ls" => "フォルダーの中身を一覧する",
        "work.bash" => "作業フォルダーでコマンドを実行する",
        "desktop.input" => "画面を取得・操作する",
        "body.look_at" => "アバターの視線を動かす",
        "body.expression" => "アバターの表情を変える",
        "body.perch" => "アバターの位置と姿勢を変える",
        "body.motion" => "アバターのモーションを再生する",
        _ => return name.to_owned(),
    };
    format!("{label}（{name}）")
}
