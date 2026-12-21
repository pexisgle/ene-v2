//! Approval cards inside the bubble: risk, arguments and the three answers.
//!
//! Everything the card says about the call comes from the host's `Approval`
//! fields: the title, the subjects the call acts on, the receiver as a person
//! knows it, the risk and how long an approval lasts. The client keeps no
//! knowledge of operation names, so a host that adds an operation needs no
//! client release for its card to read correctly.
//!
//! Approve is the only solid berry action. Deny is a soft pastel refusal, and
//! `次回から常に承認`, shown only when the host offers a rule, names exactly
//! what that rule allows. It is a ghost pill below both so a mis-click cannot grant a
//! standing permission.
//!
//! The details of the current card scroll, but its answers never do: a card
//! whose arguments outgrew the window would otherwise push its buttons out of
//! reach. The cards waiting behind it are listed by title and take their turn.

use super::*;
use crate::ui::widgets::{ButtonStyle, pill_button, status_pill};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Risk {
    Low,
    Medium,
    High,
}

/// The risk the host declared for the call. A read-only call is low, a command
/// high, and everything else — a change, an unset risk, a value this build
/// does not know — reads as the middle choice rather than being guessed from
/// the operation name.
fn risk_of(card: &w::Approval) -> Risk {
    match card.risk.as_known() {
        Some(w::ApprovalRisk::ReadOnly) => Risk::Low,
        Some(w::ApprovalRisk::Command) => Risk::High,
        _ => Risk::Medium,
    }
}

impl Risk {
    fn label(self) -> &'static str {
        match self {
            Self::Low => "読み取り",
            Self::Medium => "変更・送信",
            Self::High => "コマンド実行",
        }
    }
}

/// The title the host gave the call, or its operation identifier when the host
/// left the title empty.
fn card_title(card: &w::Approval) -> &str {
    if card.title.is_empty() {
        &card.operation
    } else {
        &card.title
    }
}

/// The receiver as a person knows it: the label the host gave, or the machine
/// identity when it gave none. A raw device UUID is only shown when the host
/// offered no label for it.
fn receiver_label(card: &w::Approval) -> &str {
    if card.receiver_label.is_empty() {
        &card.receiver
    } else {
        &card.receiver_label
    }
}

/// How long "allow for this run" lasts, in the words of the button: the run
/// the call belongs to, or the conversation turn when the host scoped it
/// smaller. An unset scope reads as the run.
fn grant_label(card: &w::Approval) -> &'static str {
    match card.grant_scope.as_known() {
        Some(w::GrantScope::Turn) => "この応答の間は許可",
        _ => "この作業の間は許可",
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
    let (_, _, border) = risk_colors(risk_of(current), &theme);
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

/// What the card is about: the title, who asked, what the call acts on and the
/// arguments.
fn details(
    window: &Window,
    card: &w::Approval,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let risk = risk_of(card);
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
        .child(header(card, risk, theme))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(format!("{companion} · 接続先: {}", receiver_label(card))),
        )
        .when(!card.subjects.is_empty(), |this| {
            this.child(subjects_block(card, theme))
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
        .child(answers(card, theme, cx))
        .when_some(card.always.as_option(), |this, rule| {
            this.child(standing_answer(window, card, rule, theme, cx))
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
            div()
                .text_xs()
                .text_color(theme.ink_placeholder)
                .child(card_title(card).to_owned())
        }))
}

/// The title the host gave, wrapping rather than truncating, with the operation
/// identifier small and muted under it, and the risk pill at the trailing edge.
fn header(card: &w::Approval, risk: Risk, theme: &Theme) -> gpui::Div {
    let (badge_bg, badge_fg, _) = risk_colors(risk, theme);
    div()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .v_flex()
                .gap(px(2.))
                .child(
                    div()
                        .h_flex()
                        .gap(px(6.))
                        .child(icon(Icon::Shield, 14., badge_fg))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink)
                                .child(card_title(card).to_owned()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_placeholder)
                        .child(card.operation.clone()),
                ),
        )
        .child(status_pill(risk.label(), None, badge_bg, badge_fg))
}

/// What the call acts on, as the tool declared it: one subject per line, small
/// and muted like a code listing.
fn subjects_block(card: &w::Approval, theme: &Theme) -> gpui::Div {
    div()
        .v_flex()
        .gap(px(2.))
        .children(card.subjects.iter().map(|subject| {
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(subject.clone())
        }))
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

fn answers(card: &w::Approval, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(8.))
        .child(answer_button(
            card,
            w::approval_answer::Choice::Allow,
            "今回だけ承認",
            ButtonStyle::new(Tone::Primary).icon(Icon::Check),
            cx,
        ))
        .when(card.for_run, |row| {
            row.child(answer_button(
                card,
                w::approval_answer::Choice::AllowForRun,
                grant_label(card),
                ButtonStyle::new(Tone::Ghost).icon(Icon::Check),
                cx,
            ))
        })
        .child(answer_button(
            card,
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

/// The standing permission of the current card.
fn standing_answer(
    window: &Window,
    card: &w::Approval,
    rule: &w::Rule,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    div()
        .h_flex()
        .flex_wrap()
        .gap(px(8.))
        .child(answer_button(
            card,
            w::approval_answer::Choice::AlwaysAllow,
            "次回から常に承認",
            ButtonStyle::new(Tone::Ghost),
            cx,
        ))
        .child(div().text_xs().text_color(theme.ink_muted).child(format!(
            "「{}」を許可するルールを保存します",
            crate::settings::rule_label(rule, &window.local.plugin_rows)
        )))
        .into_any_element()
}

fn answer_button(
    card: &w::Approval,
    choice: w::approval_answer::Choice,
    label: &'static str,
    style: ButtonStyle,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    let pod = cx.entity();
    let id = card.id.clone();
    pill_button(
        format!("approval-{}-{label}", card.id),
        label,
        style,
        &Theme::strawberry_milk(),
        move |_, cx| {
            pod.update(cx, |this, cx| {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The risk is the host's declaration, never a guess from the operation
    /// name: read-only is low, a command high, and everything else — a change,
    /// an unset risk, a value this build does not know — is the middle choice.
    #[test]
    fn risk_comes_from_the_host() {
        let risk = |declared: w::ApprovalRisk| {
            risk_of(&w::Approval {
                risk: declared.into(),
                ..Default::default()
            })
        };
        assert_eq!(risk(w::ApprovalRisk::ReadOnly), Risk::Low);
        assert_eq!(risk(w::ApprovalRisk::Change), Risk::Medium);
        assert_eq!(risk(w::ApprovalRisk::Command), Risk::High);
        assert_eq!(risk(w::ApprovalRisk::Unspecified), Risk::Medium);
        // An unset risk and a value this build does not know read as a change.
        assert_eq!(risk_of(&w::Approval::default()), Risk::Medium);
        assert_eq!(
            risk_of(&w::Approval {
                risk: 99.into(),
                ..Default::default()
            }),
            Risk::Medium
        );
    }

    /// The title is the host's words; only an empty title falls back to the
    /// operation identifier.
    #[test]
    fn the_title_falls_back_to_the_operation() {
        let card = |title: &str| w::Approval {
            operation: "work.grep".into(),
            title: title.into(),
            ..Default::default()
        };
        assert_eq!(card_title(&card("")), "work.grep");
        assert_eq!(
            card_title(&card("ファイル内の文字を検索")),
            "ファイル内の文字を検索"
        );
    }

    /// The receiver is shown as a person knows it; the machine identity appears
    /// only when the host gave no label.
    #[test]
    fn the_receiver_falls_back_to_its_machine_identity() {
        let card = |label: &str| w::Approval {
            receiver: "9f86d081884c7d659a2feaa0c55ad015".into(),
            receiver_label: label.into(),
            ..Default::default()
        };
        assert_eq!(
            receiver_label(&card("")),
            "9f86d081884c7d659a2feaa0c55ad015"
        );
        assert_eq!(receiver_label(&card("この端末")), "この端末");
    }

    /// The run button names the scope the host declared: the run unless the
    /// host scoped the grant to the conversation turn.
    #[test]
    fn the_run_button_names_its_scope() {
        let label = |scope: w::GrantScope| {
            grant_label(&w::Approval {
                grant_scope: scope.into(),
                ..Default::default()
            })
        };
        assert_eq!(label(w::GrantScope::Run), "この作業の間は許可");
        assert_eq!(label(w::GrantScope::Turn), "この応答の間は許可");
        assert_eq!(label(w::GrantScope::Unspecified), "この作業の間は許可");
        // An unset scope reads as the run.
        assert_eq!(grant_label(&w::Approval::default()), "この作業の間は許可");
    }
}
