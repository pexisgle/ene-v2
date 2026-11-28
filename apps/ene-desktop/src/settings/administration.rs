use super::*;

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

pub(super) fn device_chapter(
    settings: &Settings,
    snapshot: &w::Snapshot,
    companion_id: &str,
    local: &crate::Local,
    managed: bool,
    cx: &Context<Window>,
) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    let policy = (*settings.data.policy).clone();
    let saved = policy.clone();
    let is_active = snapshot
        .activations
        .iter()
        .any(|active| active.companion_id == companion_id && active.device_id == local.id);
    let work_auto_rule = settings
        .data
        .rules
        .iter()
        .find(|rule| rule.digest == "op:work.*" && rule.allow)
        .cloned();

    let rules = settings.data.rules.iter().map(|rule| {
        let digest = rule.digest.clone();
        let op = rule.operation.clone();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .text_xs()
                            .bg(if rule.allow {
                                theme.mint_soft
                            } else {
                                theme.danger_soft
                            })
                            .text_color(if rule.allow {
                                theme.mint_fg
                            } else {
                                theme.danger_fg
                            })
                            .child(if rule.allow { "許可" } else { "拒否" }),
                    )
                    .child(div().text_sm().child(if rule.receiver.is_empty() {
                        rule.operation.clone()
                    } else {
                        format!("{} ({})", rule.operation, rule.receiver)
                    })),
            )
            .child(
                Button::new(format!("rule-{digest}"))
                    .label("解除")
                    .on_click(cx.listener(move |owner, _, window, cx| {
                        owner.confirm_action(
                            (&format!("ルール「{op}」を解除しますか？"), None, "解除"),
                            Action::DeleteRule(w::DeleteRequest {
                                mutation: mutation(1),
                                id: digest.clone(),
                                ..Default::default()
                            }),
                            window,
                            cx,
                        );
                    })),
            )
    });

    let audit = settings.audit.iter().map(|row| {
        div()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(row.operation.clone()),
            )
            .child(div().text_color(theme.ink_muted).child(format!(
                "{} · {}",
                localize_decision(&row.decision),
                localize_source(&row.source)
            )))
    });

    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .p_4()
                .rounded_xl()
                .bg(theme.bg_surface)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(section("この端末とアバター", div()))
                .when(!companion_id.is_empty(), |card| {
                    let comp = companion_id.to_owned();
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child("この端末をアクティブにする")
                            .child(if is_active {
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(theme.mint_soft)
                                    .text_color(theme.mint_fg)
                                    .text_xs()
                                    .child("アクティブ")
                                    .into_any_element()
                            } else {
                                action(
                                    "device-activate",
                                    "アクティブにする",
                                    Action::Activate(comp),
                                    cx,
                                )
                                .primary()
                                .into_any_element()
                            }),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child("この端末の見守り（画面観察）")
                        .child(action(
                            "eyes",
                            if local.eyes { "有効" } else { "無効" },
                            Action::Eyes(!local.eyes),
                            cx,
                        )),
                )
                .when(crate::computer::available(), |card| {
                    card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(if crate::computer::portal_session() {
                                "共有ポータルでの画面取得"
                            } else {
                                "この端末の画面取得と操作"
                            })
                            .child(action(
                                "desktop-input",
                                if local.input { "有効" } else { "無効" },
                                Action::Input(!local.input),
                                cx,
                            )),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child("アバターの大きさ")
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .children([75., 100., 125., 150.].into_iter().map(|scale| {
                                    Button::new(format!("avatar-scale-{scale}"))
                                        .label(format!("{scale}%"))
                                        .when(local.avatar_scale == scale, Button::primary)
                                        .on_click(cx.listener(move |owner, _, _, cx| {
                                            owner.apply_settings(Action::AvatarScale(scale), cx)
                                        }))
                                }))
                                .child(Button::new("avatar-center").label("中央に戻す").on_click(
                                    cx.listener(|owner, _, _, cx| {
                                        owner.center_avatar(cx);
                                    }),
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().text_sm().child(local.workspace.as_ref().map_or_else(
                            || "作業フォルダー: 未設定".to_owned(),
                            |path| format!("作業フォルダー: {}", path.display()),
                        )))
                        .child(
                            Button::new("workspace")
                                .label("フォルダーを選ぶ")
                                .on_click(cx.listener(|this, _, _, cx| this.choose_workspace(cx))),
                        ),
                ),
        )
        .child(
            div()
                .p_4()
                .rounded_xl()
                .bg(theme.bg_surface)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(section(
                    "承認ルールとポリシー",
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("add-rule")
                                .label("ルールを追加")
                                .on_click(cx.listener(|window, _, w, cx| {
                                    let editor = window.editor();
                                    editor.rule_allow = true;
                                    editor.open(
                                        Form::Rule,
                                        [
                                            FieldSpec::line(
                                                "操作パターン（例: work.* / web_search）",
                                                String::new(),
                                            ),
                                            FieldSpec::line(
                                                "接続先フィルター（任意）",
                                                String::new(),
                                            ),
                                        ],
                                        w,
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("edit-policy")
                                .label("自由文ポリシーを編集")
                                .on_click(cx.listener(move |window, _, w, cx| {
                                    let editor = window.editor();
                                    editor.full_access = saved.full_access;
                                    editor.open(
                                        Form::Policy,
                                        [
                                            FieldSpec::multi(
                                                "自由文ポリシー",
                                                saved.text.clone(),
                                                4,
                                            ),
                                            FieldSpec::line(
                                                "毎回確認する操作名（カンマ区切り）",
                                                saved.always_confirm.join(", "),
                                            ),
                                        ],
                                        w,
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        ),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .p_2p5()
                        .rounded_lg()
                        .bg(theme.bg_blush)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .child("作業フォルダーの確認を省略"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.ink_muted)
                                        .child("work.*（読み取り・検索・編集）を自動許可します"),
                                ),
                        )
                        .child(
                            Button::new("toggle-work-auto")
                                .label(if work_auto_rule.is_some() {
                                    "有効"
                                } else {
                                    "無効"
                                })
                                .when(work_auto_rule.is_some(), Button::primary)
                                .on_click(cx.listener(move |owner, _, _, cx| {
                                    if let Some(existing) = &work_auto_rule {
                                        owner.apply_settings(
                                            Action::DeleteRule(w::DeleteRequest {
                                                mutation: mutation(1),
                                                id: existing.digest.clone(),
                                                ..Default::default()
                                            }),
                                            cx,
                                        );
                                    } else {
                                        owner.apply_settings(
                                            Action::PutRule(w::RuleChange {
                                                mutation: mutation(0),
                                                rule: Some(w::Rule {
                                                    digest: "op:work.*".into(),
                                                    operation: "work.*".into(),
                                                    allow: true,
                                                    ..Default::default()
                                                })
                                                .into(),
                                                ..Default::default()
                                            }),
                                            cx,
                                        );
                                    }
                                })),
                        ),
                )
                .child(div().p_3().rounded_lg().bg(theme.bg_blush).text_sm().child(
                    if policy.text.is_empty() {
                        "自由文ポリシー: 未設定".to_owned()
                    } else {
                        policy.text
                    },
                ))
                .when(!settings.data.rules.is_empty(), |card| {
                    card.child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .child("登録済みルール"),
                    )
                    .children(rules)
                })
                .child(section(
                    "判定履歴",
                    action("refresh-audit", "更新", Action::Settings, cx),
                ))
                .children(audit),
        )
        .child(plugins_section::plugins_and_danger(
            settings, local, managed, cx,
        ))
}
