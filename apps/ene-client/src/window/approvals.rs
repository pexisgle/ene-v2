//! Approval cards inside the bubble: risk, arguments and the three answers.
//!
//! Approve is the only solid berry action. Deny is a soft pastel refusal, and
//! `次回から常に承認` is a ghost pill below both so a mis-click cannot grant a
//! standing permission.

use super::*;
use crate::ui::widgets::{ButtonStyle, pill_button, status_pill};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Risk {
    Low,
    Medium,
    High,
}

/// The human name of an operation and the risk it usually carries.
fn operation_label(operation: &str) -> (&'static str, Risk) {
    match operation {
        "work.read" | "work.grep" | "work.find" | "work.ls" | "work.glob" => {
            ("フォルダーの読み取り", Risk::Low)
        }
        "work.write" | "work.edit" => ("ファイルの変更", Risk::Medium),
        "web_search" => ("Web 検索", Risk::Low),
        "desktop.input" => ("画面の取得・操作", Risk::High),
        name if name.contains("delete") || name.contains("remove") || name.contains("exec") => {
            ("危険な操作", Risk::High)
        }
        _ => ("外部ツールの実行", Risk::Medium),
    }
}

/// The effect the policy engine reported, falling back to the tool's own risk.
fn risk_from_effect(effect: &str, fallback: Risk) -> (&'static str, Risk) {
    match effect.to_ascii_lowercase().as_str() {
        "read" => ("読み取り", Risk::Low),
        "write" | "send" => ("変更・送信", Risk::Medium),
        "execute" | "delete" | "system" | "payment" => ("高リスク操作", Risk::High),
        _ => match fallback {
            Risk::Low => ("読み取り", Risk::Low),
            Risk::Medium => ("変更・送信", Risk::Medium),
            Risk::High => ("高リスク操作", Risk::High),
        },
    }
}

fn pretty_json(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| raw.to_owned())
}

fn risk_colors(risk: Risk, theme: &Theme) -> (gpui::Hsla, gpui::Hsla, gpui::Hsla) {
    match risk {
        Risk::Low => (theme.mint_soft, theme.mint_fg, theme.mint),
        Risk::Medium => (theme.amber_soft, theme.amber_fg, theme.amber),
        Risk::High => (theme.danger_soft, theme.danger_fg, theme.danger),
    }
}

/// Pending cards for all companions.
pub(super) fn render_approval_cards(
    window: &Window,
    cx: &Context<Window>,
) -> Vec<gpui::AnyElement> {
    window
        .snapshot
        .approvals
        .iter()
        .map(|card| render_card(window, card, cx))
        .collect()
}

fn render_card(window: &Window, card: &w::Approval, cx: &Context<Window>) -> gpui::AnyElement {
    let theme = Theme::strawberry_milk();
    let (op_title, fallback_risk) = operation_label(&card.operation);
    let (risk_label, risk) = risk_from_effect(&card.effect, fallback_risk);
    let (badge_bg, badge_fg, border) = risk_colors(risk, &theme);
    let expanded = window.expanded_approvals.contains(&card.id);
    let companion = window
        .snapshot
        .companions
        .iter()
        .find(|item| item.id == card.companion_id)
        .map_or(card.companion_id.as_str(), |item| item.name.as_str());
    div()
        .flex_shrink_0()
        .rounded(crate::ui::theme::radius::surface())
        .bg(theme.bg_blush)
        .border_1()
        .border_color(border)
        .p(px(12.))
        .v_flex()
        .gap(px(8.))
        .child(header(
            op_title,
            &card.operation,
            risk_label,
            badge_bg,
            badge_fg,
            &theme,
        ))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(format!("{companion} · 接続先: {}", card.receiver)),
        )
        .when(local_screen(card, window), |this| {
            this.child(div().text_xs().text_color(theme.amber_fg).child(
                if crate::computer::portal_session() {
                    "承認後、共有ポータルで送信する画面を選びます。"
                } else {
                    "承認すると ene を最小化し、操作対象に戻ります。"
                },
            ))
        })
        .child(arguments_toggle(card, expanded, &theme, cx))
        .when(expanded, |this| this.child(arguments_block(card, &theme)))
        .child(answers(card, window, &theme, cx))
        .when(card.standing_allowed, |this| {
            this.child(standing_answer(card, window, &theme, cx))
        })
        .into_any_element()
}

fn header(
    op_title: &'static str,
    operation: &str,
    risk_label: &'static str,
    badge_bg: gpui::Hsla,
    badge_fg: gpui::Hsla,
    theme: &Theme,
) -> gpui::Div {
    div()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_flex()
                .gap(px(6.))
                .child(icon(Icon::Shield, 14., badge_fg))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .truncate()
                        .child(format!("{op_title} · {operation}")),
                ),
        )
        .child(status_pill(risk_label, None, badge_bg, badge_fg))
}

fn local_screen(card: &w::Approval, window: &Window) -> bool {
    card.operation == "desktop.input" && card.device_id == window.local.id
}

fn arguments_toggle(
    card: &w::Approval,
    expanded: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let pod = cx.entity();
    let id = card.id.clone();
    pill_button(
        format!("approval-toggle-{}", card.id),
        if expanded {
            "引数の詳細を閉じる"
        } else {
            "引数の詳細を見る"
        },
        ButtonStyle::new(Tone::Ghost),
        theme,
        move |_, cx| {
            let id = id.clone();
            pod.update(cx, |this, cx| {
                if !this.expanded_approvals.remove(&id) {
                    this.expanded_approvals.insert(id);
                }
                cx.notify();
            });
        },
    )
}

fn arguments_block(card: &w::Approval, theme: &Theme) -> gpui::AnyElement {
    div()
        .id(format!("approval-args-{}", card.id))
        .p(px(8.))
        .rounded(crate::ui::theme::radius::medium())
        .bg(theme.bg_surface)
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.ink_muted)
        .max_h(px(108.))
        .overflow_y_scroll()
        .child(pretty_json(&card.arguments_json))
        .into_any_element()
}

fn answers(card: &w::Approval, window: &Window, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(8.))
        .child(answer_button(
            card,
            window,
            w::approval_answer::Choice::Allow,
            "今回だけ承認",
            ButtonStyle::new(Tone::Primary).icon(Icon::Check),
            cx,
        ))
        .child(answer_button(
            card,
            window,
            w::approval_answer::Choice::Deny,
            "拒否",
            ButtonStyle::new(Tone::Danger).icon(Icon::Close),
            cx,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.ink_placeholder)
                .child("承認すると、この1回だけ実行します。"),
        )
}

/// The standing permission, which also clears the screen for a local capture.
fn standing_answer(
    card: &w::Approval,
    window: &Window,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let pod = cx.entity();
    let id = card.id.clone();
    let digest = card.digest.clone();
    let minimize = local_screen(card, window) && !crate::computer::portal_session();
    div()
        .h_flex()
        .flex_wrap()
        .gap(px(8.))
        .pt(px(6.))
        .border_t_1()
        .border_color(theme.border)
        .child(pill_button(
            format!("approval-always-{}", card.id),
            "次回から常に承認",
            ButtonStyle::new(Tone::Ghost),
            theme,
            move |window, cx| {
                if minimize {
                    window.minimize_window();
                }
                pod.update(cx, |this, cx| {
                    answer(
                        this,
                        &id,
                        digest.clone(),
                        w::approval_answer::Choice::AlwaysAllow,
                    );
                    cx.notify();
                });
            },
        ))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("同じ接続先・同じ操作に適用"),
        )
        .into_any_element()
}

fn answer_button(
    card: &w::Approval,
    window: &Window,
    choice: w::approval_answer::Choice,
    label: &'static str,
    style: ButtonStyle,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let pod = cx.entity();
    let id = card.id.clone();
    let digest = card.digest.clone();
    let minimize = local_screen(card, window)
        && !crate::computer::portal_session()
        && choice != w::approval_answer::Choice::Deny;
    pill_button(
        format!("approval-{}-{label}", card.id),
        label,
        style,
        &Theme::strawberry_milk(),
        move |window, cx| {
            if minimize {
                window.minimize_window();
            }
            pod.update(cx, |this, cx| {
                answer(this, &id, digest.clone(), choice);
                cx.notify();
            });
        },
    )
}

/// Binds one approval answer to the exact receiver and argument digest.
fn answer(window: &mut Window, id: &str, digest: String, choice: w::approval_answer::Choice) {
    if !window.submit(Action::Answer(w::ApprovalAnswer {
        mutation: mutation(0),
        id: id.to_owned(),
        digest,
        choice: choice.into(),
        ..Default::default()
    })) {
        return;
    }
    window.expanded_approvals.remove(id);
}
