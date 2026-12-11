//! The roles of the assignment table, and how each one presents itself.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// What one role shows wherever it is listed or edited.
pub(super) struct RoleFace {
    pub label: &'static str,
    pub icon: Icon,
    pub description: &'static str,
}

/// The face of `role`.
pub(super) const fn face(role: Role) -> RoleFace {
    match role {
        Role::Dialogue => RoleFace {
            label: "対話",
            icon: Icon::MessageCircle,
            description: "会話の返答を担当します。",
        },
        Role::QuickReply => RoleFace {
            label: "即答",
            icon: Icon::Gauge,
            description: "話しかけた直後の短い返答を担当します。軽量なモデルと推論オフがおすすめです。未割り当てなら使いません。",
        },
        Role::Work => RoleFace {
            label: "作業",
            icon: Icon::SlidersVertical,
            description: "調査やファイル操作などの作業を担当します。",
        },
        Role::Perception => RoleFace {
            label: "知覚",
            icon: Icon::Eye,
            description: "画面の変化を読み取ります。",
        },
        Role::Reflection => RoleFace {
            label: "記憶の整理",
            icon: Icon::BookUser,
            description: "会話の圧縮と記憶の整理を担当します。",
        },
        Role::Policy => RoleFace {
            label: "安全判定",
            icon: Icon::Shield,
            description: "操作を実行してよいかを判定します。",
        },
        Role::Embedding => RoleFace {
            label: "埋め込み",
            icon: Icon::Search,
            description: "記憶の検索に使います。",
        },
        Role::Synthesis => RoleFace {
            label: "音声合成",
            icon: Icon::Volume2,
            description: "返答を読み上げます。",
        },
        Role::Transcription => RoleFace {
            label: "音声認識",
            icon: Icon::Mic,
            description: "話しかけた声を文字にします。",
        },
        Role::Unspecified => RoleFace {
            label: "未指定",
            icon: Icon::Plug,
            description: "",
        },
    }
}

/// The role assignment table for the active companion.
pub(super) fn table(
    settings: &Settings,
    companion: &w::Companion,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let rows = Role::ASSIGNABLE.iter().copied().map(|role| {
        div()
            .v_flex()
            .child(role_row(settings, companion, role, theme, cx))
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
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let RoleFace { label, icon, .. } = face(role);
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
                    icon,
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
            div().flex_1().min_w_0().v_flex().gap(px(2.)).child(
                div()
                    .truncate()
                    .text_xs()
                    .text_color(if assigned { theme.ink } else { theme.ink_muted })
                    .child(summary),
            ),
        )
        .child(role_pill(settings, companion, role, assigned, cx))
        .into_any_element()
}

fn role_summary(settings: &Settings, companion: &w::Companion, role: Role) -> String {
    let Some(selection) = companion.models.iter().find(|model| model.role == role) else {
        return role_fallback_label(role, companion);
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

/// What an unassigned role answers with: the first of its fallbacks the
/// companion has a model for.
fn role_fallback_label(role: Role, companion: &w::Companion) -> String {
    let assigned = |candidate: Role| companion.models.iter().any(|model| model.role == candidate);
    role.fallbacks()
        .iter()
        .find(|fallback| assigned(**fallback))
        .map_or_else(
            || "未割り当て".to_owned(),
            |fallback| format!("{}モデルを使用", face(*fallback).label),
        )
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
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }).icon(face(role).icon),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn companion_with(roles: &[Role]) -> w::Companion {
        w::Companion {
            models: roles
                .iter()
                .map(|role| w::ModelSelection {
                    role: (*role).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The wording the table shows for a role nobody assigned names the model
    /// that answers in its place.
    #[test]
    fn an_unassigned_role_names_the_first_assigned_fallback() {
        let both = companion_with(&[Role::Work, Role::Dialogue]);
        assert_eq!(role_fallback_label(Role::Policy, &both), "作業モデルを使用");
        let dialogue = companion_with(&[Role::Dialogue]);
        assert_eq!(
            role_fallback_label(Role::Policy, &dialogue),
            "対話モデルを使用"
        );
        assert_eq!(
            role_fallback_label(Role::Work, &dialogue),
            "対話モデルを使用"
        );
        assert_eq!(
            role_fallback_label(Role::Reflection, &dialogue),
            "対話モデルを使用"
        );
        assert_eq!(
            role_fallback_label(Role::Policy, &w::Companion::default()),
            "未割り当て"
        );
        // The quick reply never borrows another role's model.
        assert_eq!(role_fallback_label(Role::QuickReply, &both), "未割り当て");
    }

    /// Every role the table lists has a face, and no label is shared.
    #[test]
    fn every_assignable_role_has_its_own_face() {
        let mut labels = Vec::new();
        for role in Role::ASSIGNABLE {
            let RoleFace { label, .. } = face(*role);
            assert!(!labels.contains(&label), "{label} is listed twice");
            labels.push(label);
        }
        assert_eq!(labels.len(), Role::ASSIGNABLE.len());
    }
}
