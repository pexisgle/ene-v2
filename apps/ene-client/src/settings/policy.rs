//! The policy, the allow rules and the audit trail of `この端末`.

use super::*;
use crate::ui::widgets::ButtonStyle;

fn localize_decision(decision: &str) -> &str {
    match decision {
        "allow" | "allowed" | "Allow" => "承認",
        "deny" | "denied" | "Deny" => "拒否",
        "ask" | "confirm" | "Ask" => "カード確認",
        other => other,
    }
}

fn localize_source(source: &str) -> &str {
    match source {
        "user" | "card" => "ユーザー確認",
        "rule" => "保存ルール",
        "policy" => "安全判定",
        "hard" => "安全ガード",
        "full_access" => "FullAccess",
        other => other,
    }
}

/// The whole block: FullAccess, the `work.*` shortcut, the rules and the editor.
pub(super) fn card(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let policy = (*settings.data.policy).clone();
    let add_open = settings.creating(Form::Rule);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(widgets::section_heading(
            "許可ルールとポリシー",
            None,
            theme,
        ))
        .child(
            widgets::card(theme)
                .child(full_access_row(settings, &policy, theme, cx))
                .child(work_shortcut_row(settings, theme, cx))
                .child(policy_text_row(&policy, theme, cx))
                .children(
                    policy
                        .entries
                        .iter()
                        .map(|entry| policy_entry(&policy, entry, theme, cx)),
                )
                .children(rules(settings, theme, cx))
                .when(add_open, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, cx),
                    ))
                }),
        )
        .child(add_rule_button(add_open, cx))
        .child(
            widgets::card(theme).when(settings.creating(Form::Policy), |this| {
                this.child(widgets::expansion_fence(
                    theme,
                    forms::form_body(settings, cx),
                ))
            }),
        )
        .into_any_element()
}

fn full_access_row(
    settings: &Settings,
    policy: &w::Policy,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let full_access = policy.full_access;
    let confirm = settings.full_access_confirmation == Some(policy.revision);
    let revision = policy.revision;
    widgets::row_frame(
        false,
        "FullAccess（高リスクも自動許可）",
        None,
        if confirm && !full_access {
            div()
                .flex()
                .gap_2()
                .child(widgets::action_button(
                    "policy-full-access-cancel",
                    "取消",
                    ButtonStyle::new(Tone::Ghost),
                    cx,
                    |window, _, cx| {
                        window.editor().full_access_confirmation = None;
                        cx.notify();
                    },
                ))
                .child(widgets::action_button(
                    "policy-full-access-confirm",
                    "FullAccess を有効にする",
                    ButtonStyle::new(Tone::Danger),
                    cx,
                    move |window, _, cx| {
                        if window.editor().data.policy.revision == revision {
                            window.editor().full_access_confirmation = None;
                            window.toggle_full_access(true, cx);
                        }
                    },
                ))
                .into_any_element()
        } else {
            crate::ui::widgets::toggle_switch(
                "policy-full-access",
                full_access,
                true,
                theme,
                widgets::deferred(cx, move |window, _, cx| {
                    if full_access {
                        window.toggle_full_access(false, cx);
                    } else {
                        window.editor().full_access_confirmation = Some(revision);
                        cx.notify();
                    }
                }),
            )
            .into_any_element()
        },
        theme,
    )
}

fn work_shortcut_row(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let has_work_auto = settings
        .data
        .rules
        .iter()
        .any(|rule| rule.digest == "op:work.*" && rule.allow);
    widgets::row_frame(
        true,
        "作業フォルダーの確認を省略",
        Some(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("work.*（読み取り・検索・編集・コマンド実行）を自動許可")
                .into_any_element(),
        ),
        crate::ui::widgets::toggle_switch(
            "toggle-work-auto",
            has_work_auto,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.toggle_work_rule(!has_work_auto, cx);
            }),
        ),
        theme,
    )
}

fn policy_text_row(policy: &w::Policy, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(if policy.text.is_empty() {
                    "自由文ポリシー: 未設定".to_owned()
                } else {
                    policy.text.clone()
                }),
        )
        .child(widgets::action_button(
            "edit-policy",
            "ポリシーを編集",
            ButtonStyle::new(Tone::Ghost).icon(Icon::Shield),
            cx,
            {
                let policy = policy.clone();
                move |window, gpui, cx| {
                    let specs = [
                        FieldSpec::multi("自由文ポリシー", policy.text.clone(), 4),
                        FieldSpec::line(
                            "毎回確認する操作名（カンマ区切り）",
                            policy.always_confirm.join(", "),
                        ),
                    ];
                    let settings = window.editor();
                    settings.open(Form::Policy, String::new(), specs, gpui, cx);
                    cx.notify();
                }
            },
        ))
        .into_any_element()
}

fn rules(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    settings
        .data
        .rules
        .iter()
        .map(|rule| {
            let digest = rule.digest.clone();
            let operation = rule.operation.clone();
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(11.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(rule_badge(rule, theme))
                        .child(div().text_xs().text_color(theme.ink).child(
                            if rule.receiver.is_empty() {
                                rule.operation.clone()
                            } else {
                                format!("{} ({})", rule.operation, rule.receiver)
                            },
                        )),
                )
                .child(widgets::action_button(
                    format!("rule-{digest}"),
                    "解除",
                    ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                    cx,
                    move |window, gpui, cx| {
                        let title = format!("ルール「{operation}」を解除しますか？");
                        window.confirm_action(
                            (&title, None, "解除"),
                            Action::DeleteRule(w::DeleteRequest {
                                mutation: mutation(1),
                                id: digest.clone(),
                                ..Default::default()
                            }),
                            gpui,
                            cx,
                        );
                    },
                ))
                .into_any_element()
        })
        .collect()
}

fn add_rule_button(add_open: bool, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        "add-rule",
        if add_open {
            "閉じる"
        } else {
            "ルールを追加"
        },
        ButtonStyle::new(if add_open { Tone::Soft } else { Tone::Ghost }).icon(Icon::Plus),
        cx,
        move |window, gpui, cx| {
            if window.editor().creating(Form::Rule) {
                window.editor().close_form();
                cx.notify();
                return;
            }
            window.editor().rule_allow = true;
            let specs = [
                FieldSpec::line("操作パターン（例: work.* / web_search）", String::new()),
                FieldSpec::line("接続先フィルター（任意）", String::new()),
            ];
            let settings = window.editor();
            settings.open(Form::Rule, String::new(), specs, gpui, cx);
            cx.notify();
        },
    )
}

/// The audit history viewer.
pub(super) fn audit(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let rows = settings.audit.iter().map(|row| {
        div()
            .w_full()
            .border_t_1()
            .border_color(theme.border)
            .px(px(16.))
            .py(px(8.))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .text_xs()
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.ink)
                    .child(row.operation.clone()),
            )
            .child(div().text_color(theme.ink_muted).child(format!(
                "{} · {}",
                localize_decision(&row.decision),
                localize_source(&row.source)
            )))
            .into_any_element()
    });
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(widgets::section_heading(
            "判定履歴",
            Some(widgets::action_button(
                "refresh-audit",
                "更新",
                ButtonStyle::new(Tone::Ghost).icon(Icon::Refresh),
                cx,
                |window, _, cx| window.apply_settings(Action::Settings, cx),
            )),
            theme,
        ))
        .child(
            widgets::card(theme)
                .when(settings.audit.is_empty(), |this| {
                    this.child(
                        div()
                            .px(px(16.))
                            .py(px(12.))
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child("判定履歴はまだありません。"),
                    )
                })
                .children(rows),
        )
        .into_any_element()
}

fn rule_badge(rule: &w::Rule, theme: &Theme) -> gpui::AnyElement {
    let (label, bg, fg) = match (rule.allow, rule.effect_mode.as_known()) {
        (false, _) | (_, Some(w::RuleEffect::RULE_EFFECT_DENY)) => {
            ("拒否", theme.danger_soft, theme.danger_fg)
        }
        (_, Some(w::RuleEffect::RULE_EFFECT_CONFIRM)) => {
            ("毎回確認", theme.amber_soft, theme.amber_fg)
        }
        (_, Some(w::RuleEffect::RULE_EFFECT_ASK_LLM)) => {
            ("モデル判定", theme.amber_soft, theme.amber_fg)
        }
        _ => ("許可", theme.mint_soft, theme.mint_fg),
    };
    crate::ui::widgets::status_pill(label, None, bg, fg).into_any_element()
}

fn policy_entry(
    policy: &w::Policy,
    entry: &w::PolicyEntry,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let mut next = policy.clone();
    next.entries.retain(|item| item.id != entry.id);
    widgets::row_frame(
        true,
        "対話からの追加",
        Some(div().text_xs().child(entry.text.clone()).into_any_element()),
        widgets::action_button(
            format!("policy-remove-{}", entry.id),
            "取り消す",
            ButtonStyle::new(Tone::Ghost),
            cx,
            move |window, _, cx| {
                window.apply_settings(
                    Action::Policy(w::PolicyChange {
                        mutation: mutation(next.revision),
                        policy: Some(next.clone()).into(),
                        ..Default::default()
                    }),
                    cx,
                )
            },
        ),
        theme,
    )
}
