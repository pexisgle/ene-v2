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
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(header)
        .child(hardware_card(snapshot, studio, active, &theme, cx))
        .child(policy::card(settings, &theme, cx))
        .child(policy::audit(settings, &theme, cx))
        .child(plugins_section::plugins_and_danger(
            settings,
            studio.local,
            studio.managed,
            &theme,
            cx,
        ))
        .child(remote::card(settings, cx))
        .into_element()
}

/// Switches, avatar controls, workspace folder and declared capabilities.
fn hardware_card(
    snapshot: &w::Snapshot,
    studio: Studio<'_>,
    active: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let local = studio.local;
    let version = snapshot.host_version.clone();
    let link = if version.is_empty() {
        crate::ui::widgets::status_pill("接続中", Some(theme.mint), theme.mint_soft, theme.mint_fg)
    } else {
        crate::ui::widgets::status_pill(
            format!("接続中 (v{version})"),
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
    };
    let activation = if active {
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
        .child(eyes_row(local, theme, cx))
        .child(
            div()
                .px(px(16.))
                .pb(px(12.))
                .text_xs()
                .text_color(theme.ink_muted)
                .child(if cfg!(windows) {
                    "オンの間、活動情報をモデルの提供元に送ります。画像対応モデルには操作中のモニターの画像も送ります。"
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
        .child(avatar_block(local, theme, cx))
        .child(workspace_row(local, theme, cx))
        .child(capabilities_block(snapshot, studio.local, theme, cx))
        .into_any_element()
}

fn eyes_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let eyes = local.eyes;
    let supported = crate::network::watch_supported();
    widgets::row_frame(
        true,
        "目の見守り",
        Some(if eyes {
            crate::ui::widgets::status_pill(
                "活動を評価",
                Some(theme.mint),
                theme.mint_soft,
                theme.mint_fg,
            )
        } else {
            crate::ui::widgets::status_pill("オフ", None, theme.bg_blush, theme.ink_muted)
        }),
        crate::ui::widgets::toggle_switch(
            "dev-eyes-toggle",
            eyes,
            supported || eyes,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.apply_settings(Action::Eyes(!eyes), cx);
            }),
        ),
        theme,
    )
}

fn input_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let input = local.input;
    let title = if crate::computer::portal_session() {
        "共有ポータルでの画面取得"
    } else {
        "画面取得と操作"
    };
    widgets::row_frame(
        true,
        title,
        Some(if input {
            crate::ui::widgets::status_pill(
                "許可中",
                Some(theme.mint),
                theme.mint_soft,
                theme.mint_fg,
            )
        } else {
            crate::ui::widgets::status_pill("停止中", None, theme.bg_blush, theme.ink_muted)
        }),
        crate::ui::widgets::toggle_switch(
            "dev-computer-use",
            input,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.apply_settings(Action::Input(!input), cx);
            }),
        ),
        theme,
    )
}

fn speaker_row(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let speaker = local.speaker;
    widgets::row_frame(
        true,
        "読み上げ",
        Some(if speaker {
            crate::ui::widgets::status_pill(
                "有効",
                Some(theme.mint),
                theme.mint_soft,
                theme.mint_fg,
            )
        } else {
            crate::ui::widgets::status_pill("消音", None, theme.bg_blush, theme.ink_muted)
        }),
        crate::ui::widgets::toggle_switch(
            "dev-speaker-toggle",
            speaker,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| window.toggle_speaker_with(cx)),
        ),
        theme,
    )
}

fn pod_row(pod_visible: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    widgets::row_frame(
        true,
        "対話ポッド表示",
        Some(if pod_visible {
            crate::ui::widgets::status_pill(
                "表示中",
                Some(theme.mint),
                theme.mint_soft,
                theme.mint_fg,
            )
        } else {
            crate::ui::widgets::status_pill(
                "非表示",
                Some(theme.ink_placeholder),
                theme.bg_blush,
                theme.ink_muted,
            )
        }),
        crate::ui::widgets::toggle_switch(
            "dev-pod-toggle",
            pod_visible,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| window.toggle_pod(cx)),
        ),
        theme,
    )
}

fn avatar_block(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let scale = local.avatar_scale;
    let chips = [75_f32, 100., 125., 150.].into_iter().map(|percent| {
        let selected = (scale - percent).abs() < 1.0;
        widgets::action_button(
            format!("avatar-scale-{percent}"),
            format!("{percent}%"),
            ButtonStyle::new(if selected { Tone::Primary } else { Tone::Ghost }),
            cx,
            move |window, _, cx| window.apply_settings(Action::AvatarScale(percent), cx),
        )
    });
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(14.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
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
                    "中央に戻す",
                    ButtonStyle::new(Tone::Ghost).icon(Icon::Crosshair),
                    cx,
                    |window, _, cx| window.center_avatar(cx),
                )),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink_muted)
                        .child("表示倍率"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(chips),
                ),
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
        .flex()
        .flex_row()
        .items_center()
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
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let mut pills: Vec<AnyElement> =
        this_device(snapshot, &local.id).map_or_else(Vec::new, |device| {
            device
                .declared_capabilities
                .iter()
                .map(|capability| {
                    let name = capability.name.clone();
                    let mut names = device.granted_names.clone();
                    let granted = names.contains(&name);
                    if granted {
                        names.retain(|current| current != &name);
                    } else {
                        names.push(name.clone());
                    }
                    let id = device.id.clone();
                    let revision = device.grants_revision;
                    widgets::action_button(
                        format!("capability-{name}"),
                        format!("{} {name}", if granted { "許可済み" } else { "未許可" }),
                        ButtonStyle::new(if granted { Tone::Soft } else { Tone::Ghost }),
                        cx,
                        move |window, _, cx| {
                            window.apply_settings(
                                Action::DeviceCapabilities(w::DeviceCapabilityChange {
                                    mutation: crate::network::mutation(revision),
                                    device_id: id.clone(),
                                    names: names.clone(),
                                    ..Default::default()
                                }),
                                cx,
                            )
                        },
                    )
                })
                .collect()
        });
    if pills.is_empty() {
        pills.push(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("登録なし")
                .into_any_element(),
        );
    }
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(14.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child("この端末の公開機能"),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.))
                .children(pills),
        )
        .into_any_element()
}
