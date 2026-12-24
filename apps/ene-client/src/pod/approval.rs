//! The card that asks whether a tool may run.
//!
//! Everything it says comes from the host, so a new operation reads correctly
//! without a new client. What the call would do may scroll; the answers are
//! always in view.

use super::Pod;
use crate::ui::{TagVariant, folded, pill};
use ene_rpc as w;
use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window,
    base::StyledExt as _,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::FluentBuilder as _,
};
use w::{ApprovalRisk, approval::Scope, approval_answer::Choice};

/// How the host judged the call. One this client does not know reads as a change.
fn risk(card: &w::Approval) -> (TagVariant, &'static str) {
    match card.risk.as_known() {
        Some(ApprovalRisk::ReadOnly) => (TagVariant::Success, "読み取り"),
        Some(ApprovalRisk::Command) => (TagVariant::Danger, "コマンド実行"),
        _ => (TagVariant::Warning, "変更・送信"),
    }
}

/// How long the permission for the scope of a call lasts.
fn scope(card: &w::Approval) -> &'static str {
    match card.scope {
        Some(Scope::TurnId(_)) => "この応答の間は許可",
        _ => "この作業の間は許可",
    }
}

/// The name the host gave, or the identifier when it has none.
fn named<'a>(name: &'a str, identifier: &'a str) -> &'a str {
    if name.is_empty() { identifier } else { name }
}

fn arguments(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| json.to_owned())
}

impl Pod {
    /// The card that waits longest, and the names of the ones behind it.
    pub(super) fn approval(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut cards = self.host.read(cx).snapshot.approvals.iter().cloned();
        let Some(card) = cards.next() else {
            return gpui::Empty.into_any_element();
        };
        let behind = cards
            .map(|card| named(&card.title, &card.operation).to_owned())
            .collect::<Vec<_>>();
        let quiet = cx.theme().muted_foreground;
        let details = div()
            .id("call")
            .min_h_0()
            .overflow_y_scroll()
            .v_flex()
            .gap_2()
            .text_xs()
            .text_color(quiet)
            .child(self.call(&card, window, cx))
            .when(!behind.is_empty(), |details| {
                details
                    .child(format!("ほかに {} 件の確認待ち", behind.len()))
                    .children(behind)
            });
        div()
            .min_h_0()
            .v_flex()
            .gap_3()
            .child(details)
            .child(self.answers(&card, cx))
            .into_any_element()
    }

    /// What would run, where, and on what.
    fn call(&self, card: &w::Approval, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let (tone, danger) = risk(card);
        let title = div()
            .h_flex()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .text_sm()
                    .font_bold()
                    .text_color(cx.theme().foreground)
                    .child(named(&card.title, &card.operation).to_owned()),
            )
            .child(pill(tone, danger));
        let companion = self.host.read(cx).companion(&card.companion_id);
        let companion = companion.map_or(&card.companion_id, |companion| &companion.name);
        let receiver = named(&card.receiver_label, &card.receiver);
        let place = format!("{companion} · {} · 接続先: {receiver}", card.operation);
        let id = format!("arguments of {}", card.id);
        let (toggle, shown) = folded(id, "引数の詳細", window, cx);
        let toggle = toggle.ghost().xsmall();
        div()
            .v_flex()
            .gap_2()
            .child(title)
            .child(place)
            .children(card.subjects.iter().cloned())
            .child(div().flex().child(toggle))
            .when(shown, |call| {
                call.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(cx.theme().muted)
                        .child(arguments(&card.arguments_json)),
                )
            })
    }

    fn answers(&self, card: &w::Approval, cx: &mut Context<Self>) -> gpui::Div {
        let answer = |choice: Choice, label: &'static str, cx: &mut Context<Self>| {
            let answer = w::ApprovalAnswer {
                id: card.id.clone(),
                choice: choice.into(),
                ..Default::default()
            };
            Button::new(label)
                .small()
                .label(label)
                .on_click(cx.listener(move |pod, _, _, cx| {
                    let answer = answer.clone();
                    pod.tell(cx, async move |clients| {
                        clients.chat.answer(answer).await?;
                        Ok(())
                    });
                }))
        };
        let once = answer(Choice::Allow, "今回だけ承認", cx).primary();
        let refuse = answer(Choice::Deny, "拒否", cx).danger().outline();
        let during = card
            .for_scope
            .then(|| answer(Choice::AllowForScope, scope(card), cx).outline());
        // A lasting permission is set apart, so it is not given by a slip.
        let always = card.always.as_option().map(|rule| {
            let covers = if rule.arguments_json.is_empty() {
                "この接続先でのこの操作を、次から確認しません。"
            } else {
                "引数もこれと同じ呼び出しだけを、次から確認しません。"
            };
            div()
                .h_flex()
                .gap_2()
                .child(answer(Choice::AlwaysAllow, "次回から常に承認", cx).ghost())
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(covers),
                )
        });
        div()
            .flex_none()
            .v_flex()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(once)
                    .children(during)
                    .child(refuse),
            )
            .children(always)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The risk is what the host says it is, never a guess from the name.
    #[test]
    fn a_risk_nobody_knows_reads_as_a_change() {
        for (declared, word) in [
            (ApprovalRisk::ReadOnly.into(), "読み取り"),
            (ApprovalRisk::Command.into(), "コマンド実行"),
            (ApprovalRisk::Change.into(), "変更・送信"),
            (ApprovalRisk::Unspecified.into(), "変更・送信"),
            (99.into(), "変更・送信"),
        ] {
            let card = w::Approval {
                risk: declared,
                ..Default::default()
            };
            assert_eq!(risk(&card).1, word);
        }
    }

    #[test]
    fn a_permission_names_what_it_lasts_for() {
        for (lasts, label) in [
            (Some(Scope::RunId("run".into())), "この作業の間は許可"),
            (Some(Scope::TurnId("turn".into())), "この応答の間は許可"),
            (None, "この作業の間は許可"),
        ] {
            let card = w::Approval {
                scope: lasts,
                ..Default::default()
            };
            assert_eq!(scope(&card), label);
        }
    }
}
