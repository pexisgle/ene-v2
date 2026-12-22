//! The policy and the allow rules of `この端末`.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// The whole block: the mode, the `work.*` shortcut, the policy and the rules.
pub(super) fn card(
    settings: &Settings,
    snapshot: &w::Snapshot,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let policy = (*settings.data.policy).clone();
    let add_open = settings.creating(Form::Rule);
    div()
        .w_full()
        .v_flex()
        .gap(px(4.))
        .child(widgets::section_heading("操作の確認", None, theme))
        .child(
            widgets::card(theme)
                .child(mode_row(&policy, theme, cx))
                .child(work_shortcut_row(settings, theme, cx))
                .child(policy_text_row(&policy, theme, cx))
                .children(rules(settings, snapshot, theme, cx))
                .when(add_open, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, Form::Rule, cx),
                    ))
                }),
        )
        .child(add_rule_button(add_open, cx))
        .when(settings.creating(Form::Policy), |this| {
            this.child(widgets::card(theme).child(widgets::expansion_fence(
                theme,
                forms::form_body(settings, Form::Policy, cx),
            )))
        })
        .into_any_element()
}

fn mode_row(policy: &w::Policy, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let current = match policy.mode.as_known() {
        Some(mode @ (w::ApprovalMode::Auto | w::ApprovalMode::Full)) => mode,
        _ => w::ApprovalMode::Standard,
    };
    let modes = [
        (
            w::ApprovalMode::Standard,
            "標準",
            "読み取り以外を確認します",
        ),
        (
            w::ApprovalMode::Auto,
            "自動",
            "安全判定のモデルが止めた操作だけ確認します",
        ),
        (
            w::ApprovalMode::Full,
            "全承認",
            "確認せずに実行します（拒否ルールは有効）",
        ),
    ];
    let detail = modes
        .iter()
        .find(|(mode, ..)| *mode == current)
        .map_or("", |(_, _, detail)| detail);
    let buttons = modes.into_iter().map(|(mode, label, _)| {
        let mut changed = policy.clone();
        changed.mode = mode.into();
        crate::ui::widgets::pill_button(
            format!("policy-mode-{label}"),
            label,
            ButtonStyle::new(if mode == current { Tone::Primary } else { Tone::Ghost }),
            theme,
            widgets::deferred(cx, move |window, gpui, cx| {
                let action = Action::Policy(changed.clone());
                if mode == w::ApprovalMode::Full {
                    window.confirm_action(
                        Confirmation::new("全承認にしますか？", "全承認にする", Icon::Shield)
                            .detail("確認せずに操作を実行します。拒否ルールと「確認」ルールは引き続き適用されます。"),
                        action, gpui, cx,
                    );
                } else {
                    window.apply_settings(action, cx);
                }
            }),
        )
    });
    widgets::row_frame(
        false,
        "モード",
        Some(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(detail)
                .into_any_element(),
        ),
        div()
            .h_flex()
            .gap(px(4.))
            .children(buttons)
            .into_any_element(),
        theme,
    )
}

fn work_shortcut_row(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let allowed = settings
        .data
        .rules
        .iter()
        .find(|rule| {
            rule.operation == "work.*"
                && rule.pattern.is_empty()
                && rule.effect == w::RuleEffect::Allow
        })
        .map(|rule| rule.id.clone());
    widgets::row_frame(
        true,
        "作業フォルダーの確認を省略",
        Some(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("work.*（読み取り・検索・編集・コマンド実行）を許可")
                .into_any_element(),
        ),
        crate::ui::widgets::toggle_switch(
            "toggle-work-auto",
            allowed.is_some(),
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                let action = match &allowed {
                    Some(id) => Action::DeleteRule(w::Id {
                        id: id.clone(),
                        ..Default::default()
                    }),
                    None => Action::PutRule(w::Rule {
                        operation: "work.*".into(),
                        effect: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    }),
                };
                window.apply_settings(action, cx);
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
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(if policy.text.is_empty() {
                    "自由文ポリシー（自動モードの判定基準）: 未設定".to_owned()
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
                let text = policy.text.clone();
                move |window, gpui, cx| {
                    let specs = [FieldSpec::multi("自由文ポリシー", text.clone(), 4)];
                    let settings = window.editor();
                    settings.open(Form::Policy, String::new(), specs, gpui, cx);
                    cx.notify();
                }
            },
        ))
        .into_any_element()
}

/// How a rule reads: `receiver: operation(pattern) arguments`, leaving out
/// what it does not narrow.
///
/// The operation reads as the title of the connected device's capability of
/// that name, when one declares it: a device says how its own capabilities are
/// read, and a rule the person saved names one of them. A capability nothing
/// declares any more keeps its operation.
pub(crate) fn rule_label(rule: &w::Rule, title: Option<&str>) -> String {
    let mut label = title.unwrap_or(&rule.operation).to_owned();
    if !rule.pattern.is_empty() {
        label = format!("{label}({})", rule.pattern);
    }
    if !rule.receiver.is_empty() {
        label = format!("{}: {label}", rule.receiver);
    }
    if !rule.arguments_json.is_empty() {
        label = format!("{label} {}", rule.arguments_json);
    }
    label
}

/// The titles the connected devices declare, by capability name.
fn titles(snapshot: &w::Snapshot) -> Vec<(&str, &str)> {
    snapshot
        .devices
        .iter()
        .flat_map(|device| device.capabilities.iter())
        .filter_map(|entry| entry.capability.as_option())
        .filter(|capability| !capability.title.is_empty())
        .map(|capability| (capability.name.as_str(), capability.title.as_str()))
        .collect()
}

fn rules(
    settings: &Settings,
    snapshot: &w::Snapshot,
    theme: &Theme,
    cx: &Context<Window>,
) -> Vec<AnyElement> {
    let titles = titles(snapshot);
    settings
        .data
        .rules
        .iter()
        .map(|rule| {
            let id = rule.id.clone();
            let title = titles
                .iter()
                .find(|(name, _)| *name == rule.operation)
                .map(|(_, title)| *title);
            let label = rule_label(rule, title);
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(11.))
                .h_flex()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .h_flex()
                        .min_w_0()
                        .gap(px(8.))
                        .child(rule_badge(rule, theme))
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.ink)
                                .child(label.clone()),
                        ),
                )
                .child(widgets::action_button(
                    format!("rule-{id}"),
                    "解除",
                    ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                    cx,
                    move |window, gpui, cx| {
                        window.confirm_action(
                            Confirmation::new("ルールを解除しますか？", "解除する", Icon::Shield)
                                .subject(label.clone()),
                            Action::DeleteRule(w::Id {
                                id: id.clone(),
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
            window.editor().rule_effect = w::RuleEffect::Allow;
            let specs = [
                FieldSpec::line("操作名（例: work.* / plugin.*）", String::new()),
                FieldSpec::line("対象のパターン（任意。例: src/** / *.env）", String::new()),
                FieldSpec::line("相手（任意。例: mcp/接続ID。空ならすべて）", String::new()),
            ];
            let settings = window.editor();
            settings.open(Form::Rule, String::new(), specs, gpui, cx);
            cx.notify();
        },
    )
}

fn rule_badge(rule: &w::Rule, theme: &Theme) -> gpui::AnyElement {
    let (label, bg, fg) = match rule.effect.as_known() {
        Some(w::RuleEffect::Allow) => ("許可", theme.mint_soft, theme.mint_fg),
        Some(w::RuleEffect::Ask) => ("確認", theme.amber_soft, theme.amber_fg),
        _ => ("拒否", theme.danger_soft, theme.danger_fg),
    };
    crate::ui::widgets::status_pill(label, None, bg, fg).into_any_element()
}
