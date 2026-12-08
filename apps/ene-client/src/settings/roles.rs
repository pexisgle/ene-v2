//! The roles of the assignment table and the icon each one carries.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The roles, in the order the assignment table lists them: the ones a model
/// call runs for first, then the ones that drive the voice and the eyes.
pub(super) const ROLES: &[(Role, &str)] = &[
    (Role::Dialogue, "対話"),
    (Role::Work, "作業"),
    (Role::Perception, "知覚"),
    (Role::Reflection, "記憶の整理"),
    (Role::Policy, "安全判定"),
    (Role::Reflex, "反射"),
    (Role::Embedding, "埋め込み"),
    (Role::Synthesis, "音声合成"),
    (Role::Transcription, "音声認識"),
];

/// What the reflex role does, shown in its row as the hint it carries.
pub(super) const REFLEX_HINT: &str = "話し終えた直後の即答。本回答はこのあと対話モデルがする。軽量・高速なモデルと推論オフを推奨。未設定なら使わない。";

/// The icon the assignment table shows beside each role.
pub(super) const fn role_icon(role: Role) -> Icon {
    match role {
        Role::Dialogue => Icon::MessageCircle,
        Role::Work => Icon::SlidersVertical,
        Role::Perception => Icon::Eye,
        Role::Reflection => Icon::BookUser,
        Role::Policy => Icon::Shield,
        Role::Reflex => Icon::Gauge,
        Role::Embedding => Icon::Search,
        Role::Synthesis => Icon::Volume2,
        Role::Transcription => Icon::Mic,
        Role::Unspecified => Icon::Plug,
    }
}

/// The eight-role assignment table for the active companion.
pub(super) fn table(
    settings: &Settings,
    companion: &w::Companion,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let rows = ROLES.iter().copied().map(|(role, label)| {
        div()
            .v_flex()
            .child(role_row(settings, companion, role, label, theme, cx))
            .when(
                settings.editing(Form::Role, &companion.id) && settings.role == role,
                |row| {
                    row.child(widgets::expansion_fence(
                        theme,
                        role_editor::render(settings, cx),
                    ))
                },
            )
    });
    div()
        .w_full()
        .v_flex()
        .gap(px(4.))
        .child(widgets::section_heading(
            "用途ごとのモデル割り当て",
            Some(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(companion.name.clone())
                    .into_any_element(),
            ),
            theme,
        ))
        .child(widgets::card(theme).children(rows))
        .into_any_element()
}

/// One assignment row: role icon, who serves it and the edit pill.
fn role_row(
    settings: &Settings,
    companion: &w::Companion,
    role: Role,
    label: &'static str,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let assigned = companion
        .models
        .iter()
        .any(|selection| selection.role == role);
    let summary = role_summary(settings, companion, role);
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(12.))
        .px(px(16.))
        .py(px(9.))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .h_flex()
                .gap(px(8.))
                .child(crate::ui::icons::icon(
                    role_icon(role),
                    14.,
                    if assigned {
                        theme.accent
                    } else {
                        theme.ink_placeholder
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink)
                        .w(px(96.))
                        .child(label),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .v_flex()
                .gap(px(2.))
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(if assigned { theme.ink } else { theme.ink_muted })
                        .child(summary),
                )
                // The reflex role is the one a reader has to be told about:
                // it is optional and only shortens the wait for the answer.
                .children((role == Role::Reflex).then(|| {
                    div()
                        .text_xs()
                        .text_color(theme.ink_placeholder)
                        .child(REFLEX_HINT)
                })),
        )
        .child(role_pill(settings, companion, role, assigned, cx))
        .into_any_element()
}

fn role_summary(settings: &Settings, companion: &w::Companion, role: Role) -> String {
    let Some(selection) = companion.models.iter().find(|model| model.role == role) else {
        return role_fallback_label(role, companion).to_owned();
    };
    let provider = settings
        .data
        .connections
        .iter()
        .find(|connection| connection.id == selection.connection_id)
        .map_or(selection.connection_id.as_str(), |connection| {
            connection.name.as_str()
        });
    format!("{provider} / {}", selection.model)
}

fn role_fallback_label(role: Role, companion: &w::Companion) -> &'static str {
    let has = |candidate: Role| companion.models.iter().any(|model| model.role == candidate);
    match role {
        Role::Work if has(Role::Dialogue) => "対話モデルを使用",
        Role::Perception | Role::Reflection if has(Role::Dialogue) => "対話モデルを使用",
        Role::Policy if has(Role::Work) => "作業モデルを使用",
        Role::Policy if has(Role::Dialogue) => "対話モデルを使用",
        _ => "未割り当て",
    }
}

fn role_pill(
    settings: &Settings,
    companion: &w::Companion,
    role: Role,
    assigned: bool,
    cx: &Context<Window>,
) -> AnyElement {
    let open = settings.editing(Form::Role, &companion.id) && settings.role == role;
    let target = companion.clone();
    widgets::action_button(
        format!("role-edit-{role:?}"),
        if open {
            "閉じる"
        } else if assigned {
            "変更"
        } else {
            "割り当て"
        },
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }).icon(role_icon(role)),
        cx,
        move |window, gpui, cx| {
            if window.editor().editing(Form::Role, &target.id) && window.editor().role == role {
                window.editor().close_form();
            } else {
                role_editor::open(window.editor(), &target, role, gpui, cx);
            }
            cx.notify();
        },
    )
}
