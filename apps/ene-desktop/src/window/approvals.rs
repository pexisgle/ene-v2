use super::*;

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

#[derive(Clone, Copy)]
enum Risk {
    Low,
    Medium,
    High,
}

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

pub(super) fn render_approval_cards(
    window: &Window,
    cx: &Context<Window>,
) -> Vec<gpui::AnyElement> {
    let theme = Theme::strawberry_milk();
    window
        .snapshot
        .approvals
        .iter()
        .filter(|card| card.companion_id == window.companion)
        .map(|card| {
            let (op_title, fallback_risk) = operation_label(&card.operation);
            let (risk_label, risk) = risk_from_effect(&card.effect, fallback_risk);
            let (badge_bg, badge_fg, border_color) = match risk {
                Risk::Low => (theme.mint_soft, theme.mint_fg, theme.mint),
                Risk::Medium => (theme.amber_soft, theme.amber_fg, theme.amber),
                Risk::High => (theme.danger_soft, theme.danger_fg, theme.danger),
            };
            let expanded = window.expanded_approvals.contains(&card.id);
            let toggle_id = card.id.clone();
            let local_screen =
                card.operation == "desktop.input" && card.device_id == window.local.id;
            let make_answer = |choice: w::approval_answer::Choice,
                               label: &'static str,
                               primary: bool,
                               danger: bool| {
                let id = card.id.clone();
                let digest = card.digest.clone();
                Button::new(format!("approval-{}-{label}", card.id))
                    .label(label)
                    .when(primary, Button::primary)
                    .when(danger, Button::danger)
                    .on_click(cx.listener(move |this, _, win, _| {
                        if local_screen
                            && !crate::computer::portal_session()
                            && choice != w::approval_answer::Choice::Deny
                        {
                            win.minimize_window();
                        }
                        this.submit(Action::Answer(w::ApprovalAnswer {
                            mutation: mutation(0),
                            id: id.clone(),
                            digest: digest.clone(),
                            choice: choice.into(),
                            ..Default::default()
                        }));
                    }))
            };
            div()
                .rounded_xl()
                .bg(theme.bg_surface)
                .border_1()
                .border_color(border_color)
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(icon(Icon::Shield, 16., border_color))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .child(format!("{op_title} · {}", card.operation)),
                                ),
                        )
                        .child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(badge_bg)
                                .text_color(badge_fg)
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(risk_label),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(format!("接続先: {}", card.receiver)),
                )
                .when(local_screen, |view| {
                    view.child(div().text_xs().text_color(theme.amber_fg).child(
                        if crate::computer::portal_session() {
                            "承認後、共有ポータルで送信する画面を選びます。"
                        } else {
                            "承認すると ene を最小化し、操作対象に戻ります。"
                        },
                    ))
                })
                .child(
                    div().flex().items_center().child(
                        Button::new(format!("approval-toggle-{}", card.id))
                            .label(if expanded {
                                "引数の詳細を閉じる"
                            } else {
                                "引数の詳細を見る"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.expanded_approvals.remove(&toggle_id) {
                                    this.expanded_approvals.insert(toggle_id.clone());
                                }
                                cx.notify();
                            })),
                    ),
                )
                .when(expanded, |view| {
                    view.child(
                        div()
                            .text_xs()
                            .id(format!("approval-args-{}", card.id))
                            .p_2()
                            .rounded_md()
                            .bg(theme.bg_blush)
                            .border_1()
                            .border_color(theme.border)
                            .max_h(px(120.0))
                            .overflow_y_scroll()
                            .child(pretty_json(&card.arguments_json)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(make_answer(
                            w::approval_answer::Choice::Allow,
                            "今回だけ承認",
                            true,
                            false,
                        ))
                        .child(make_answer(
                            w::approval_answer::Choice::Deny,
                            "拒否",
                            false,
                            true,
                        )),
                )
                .when(!card.card_only, |view| {
                    view.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_1()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(make_answer(
                                w::approval_answer::Choice::AlwaysAllow,
                                "次回から常に承認",
                                false,
                                false,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.ink_muted)
                                    .child("同じ接続先・同じ操作に適用"),
                            ),
                    )
                })
                .into_any_element()
        })
        .collect()
}
