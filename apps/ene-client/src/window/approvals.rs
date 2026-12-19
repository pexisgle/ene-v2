//! Approval cards inside the bubble: risk, arguments and the three answers.
//!
//! Approve is the only solid berry action. Deny is a soft pastel refusal, and
//! `次回から常に承認`, shown only when the host offers a rule, names exactly
//! what that rule allows. It is a ghost pill below both so a mis-click cannot grant a
//! standing permission.
//!
//! The details of the current card scroll, but its answers never do: a card
//! whose arguments outgrew the window would otherwise push its buttons out of
//! reach. The cards waiting behind it are listed by name and take their turn.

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
        "work.read" | "work.grep" | "work.find" | "work.ls" => ("フォルダーの読み取り", Risk::Low),
        "work.write" | "work.edit" => ("ファイルの変更", Risk::Medium),
        "web_search" => ("Web 検索", Risk::Low),
        "desktop.input" => ("画面の取得・操作", Risk::High),
        name if name.contains("delete") || name.contains("remove") || name.contains("exec") => {
            ("危険な操作", Risk::High)
        }
        _ => ("外部ツールの実行", Risk::Medium),
    }
}

impl Risk {
    fn label(self) -> &'static str {
        match self {
            Self::Low => "読み取り",
            Self::Medium => "変更・送信",
            Self::High => "高リスク操作",
        }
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

/// The pending approvals: the current card, with the ones behind it named.
///
/// The choices of the current card are the last thing in the column and never
/// scroll, so `承認` and `拒否` stay visible however tall its arguments are.
pub(super) fn render_pending(window: &Window, cx: &Context<Window>) -> gpui::AnyElement {
    let mut pending = window.snapshot.approvals.iter();
    let Some(current) = pending.next() else {
        return div().into_any_element();
    };
    let further = pending.collect::<Vec<_>>();
    let theme = Theme::strawberry_milk();
    let (_, risk) = operation_label(&current.operation);
    let (_, _, border) = risk_colors(risk, &theme);
    div()
        .flex_1()
        .min_h_0()
        .v_flex()
        .gap(px(8.))
        .rounded(crate::ui::theme::radius::surface())
        .bg(theme.bg_blush)
        .border_1()
        .border_color(border)
        .p(px(12.))
        .child(
            div()
                .id("approval-details")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .v_flex()
                .gap(px(8.))
                .child(details(window, current, &theme, cx))
                .when(!further.is_empty(), |this| {
                    this.child(waiting(&further, &theme))
                }),
        )
        .child(choices(window, current, &theme, cx))
        .into_any_element()
}

/// What the card is about: the operation, who asked and the arguments.
fn details(
    window: &Window,
    card: &w::Approval,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let (op_title, risk) = operation_label(&card.operation);
    let (badge_bg, badge_fg, _) = risk_colors(risk, theme);
    let expanded = window.expanded_approvals.contains(&card.id);
    let companion = window
        .snapshot
        .companions
        .iter()
        .find(|item| item.id == card.companion_id)
        .map_or(card.companion_id.as_str(), |item| item.name.as_str());
    div()
        .flex_shrink_0()
        .v_flex()
        .gap(px(8.))
        .child(header(
            op_title,
            &card.operation,
            risk.label(),
            badge_bg,
            badge_fg,
            theme,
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
        .child(arguments_toggle(card, expanded, theme, cx))
        .when(expanded, |this| this.child(arguments_block(card, theme)))
        .into_any_element()
}

/// The answers of the current card, pinned below the scrolling details.
fn choices(
    window: &Window,
    card: &w::Approval,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    div()
        .flex_shrink_0()
        .v_flex()
        .gap(px(8.))
        .pt(px(8.))
        .border_t_1()
        .border_color(theme.border)
        .child(answers(card, window, theme, cx))
        .when_some(card.always.as_option(), |this, rule| {
            this.child(standing_answer(card, rule, window, theme, cx))
        })
        .into_any_element()
}

/// The cards behind the current one, which take their turn once it is answered.
fn waiting(cards: &[&w::Approval], theme: &Theme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .v_flex()
        .gap(px(2.))
        .border_t_1()
        .border_color(theme.border)
        .pt(px(6.))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(format!("ほかに {} 件の確認待ち", cards.len())),
        )
        .children(cards.iter().map(|card| {
            let (op_title, _) = operation_label(&card.operation);
            div()
                .text_xs()
                .text_color(theme.ink_placeholder)
                .child(format!("{op_title} · {}", card.operation))
        }))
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
        .when(card.for_run, |row| {
            row.child(answer_button(
                card,
                window,
                w::approval_answer::Choice::AllowForRun,
                "この作業の間は許可",
                ButtonStyle::new(Tone::Ghost).icon(Icon::Check),
                cx,
            ))
        })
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
    rule: &w::Rule,
    window: &Window,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    div()
        .h_flex()
        .flex_wrap()
        .gap(px(8.))
        .child(answer_button(
            card,
            window,
            w::approval_answer::Choice::AlwaysAllow,
            "次回から常に承認",
            ButtonStyle::new(Tone::Ghost),
            cx,
        ))
        .child(div().text_xs().text_color(theme.ink_muted).child(format!(
            "「{}」を許可するルールを保存します",
            crate::settings::rule_label(rule)
        )))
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
    let companion = card.companion_id.clone();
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
                if minimize {
                    this.minimized_for = Some(companion.clone());
                }
                answer(this, &id, choice);
                cx.notify();
            });
        },
    )
}

fn answer(window: &mut Window, id: &str, choice: w::approval_answer::Choice) {
    if !window.submit(Action::Answer(w::ApprovalAnswer {
        id: id.to_owned(),
        choice: choice.into(),
        ..Default::default()
    })) {
        return;
    }
    window.expanded_approvals.remove(id);
}
