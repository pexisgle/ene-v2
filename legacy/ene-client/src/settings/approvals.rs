//! `操作の確認`: when the companions ask first, and the rules that answer for the
//! person.

use super::{
    controls::{action, button, choice, on},
    fields::Fields,
    host, order,
    sheet::{Editor, confirm, edit},
    tell,
};
use crate::{
    host::Answer,
    ui::{TagVariant, pill},
};
use ene_rpc::{self as w, ApprovalMode, RuleEffect};
use gpui::{
    App, ParentElement as _, SharedString, Styled as _,
    base::StyledExt as _,
    component::{
        button::ButtonVariants as _,
        setting::{SettingField, SettingGroup, SettingItem},
    },
    div,
};
use std::rc::Rc;

const MODES: &[(&str, ApprovalMode)] = &[
    ("標準", ApprovalMode::Standard),
    ("自動", ApprovalMode::Auto),
    ("全承認", ApprovalMode::Full),
];

const EFFECTS: &[(&str, buffa::EnumValue<RuleEffect>)] = &[
    ("許可", buffa::EnumValue::Known(RuleEffect::Allow)),
    ("確認", buffa::EnumValue::Known(RuleEffect::Ask)),
    ("拒否", buffa::EnumValue::Known(RuleEffect::Deny)),
];

pub(super) fn groups(cx: &App) -> Vec<SettingGroup> {
    let host = host(cx);
    let policy = &host.settings.policy;
    let mode = policy.mode.as_known().unwrap_or_default();
    let meaning = match mode {
        ApprovalMode::Standard => "読み取り以外を確認します。",
        ApprovalMode::Auto => "安全判定のモデルが止めた操作だけ確認します。",
        ApprovalMode::Full => "確認せずに実行します（拒否ルールは有効）。",
    };
    let basis = if policy.text.is_empty() {
        "未設定".to_owned()
    } else {
        policy.text.clone()
    };
    let asking = SettingGroup::new()
        .title("確認のしかた")
        .item(choice("モード", MODES, move |_| mode, choose).description(meaning))
        .item(
            action("自動モードの判断基準", "編集", |cx| {
                edit((*self::host(cx).settings.policy).clone(), cx);
            })
            .description(basis),
        )
        .item(work_in_folder(cx));
    let rules = host.settings.rules.iter();
    let rules = SettingGroup::new()
        .title("ルール")
        .items(rules.map(|rule| rule_row(rule, &host.snapshot)))
        .item(
            action("ルールを追加", "追加", |cx| {
                let rule = w::Rule {
                    effect: RuleEffect::Allow.into(),
                    ..Default::default()
                };
                edit(rule, cx);
            })
            .description("操作名と対象で、確認するかどうかを決めます。"),
        );
    vec![asking, rules]
}

/// Changes when the person is asked, once they agreed to never being asked.
fn choose(mode: ApprovalMode, cx: &mut App) {
    let policy = w::Policy {
        mode: mode.into(),
        ..(*host(cx).settings.policy).clone()
    };
    let save = move |cx: &mut App| {
        let policy = policy.clone();
        tell(cx, async move |clients| {
            clients.settings.put_policy(policy).await
        });
    };
    if mode == ApprovalMode::Full {
        confirm(
            "全承認にしますか？",
            "確認せずに操作を実行します。拒否ルールと「確認」ルールは引き続き適用されます。",
            "全承認にする",
            cx,
            save,
        );
    } else {
        save(cx);
    }
}

/// The switch for the one rule that lets work in the folder go on unasked.
fn work_in_folder(cx: &App) -> SettingItem {
    let unasked = |rule: &&w::Rule| {
        (rule.operation.as_str(), rule.pattern.as_str()) == ("work.*", "")
            && rule.effect == RuleEffect::Allow
    };
    let rule = host(cx).settings.rules.iter().find(unasked).cloned();
    let on = rule.is_some();
    let field = SettingField::switch(
        move |_| on,
        move |_, cx| {
            if let Some(rule) = &rule {
                return forget(rule, cx);
            }
            let rule = w::Rule {
                operation: "work.*".to_owned(),
                effect: RuleEffect::Allow.into(),
                ..Default::default()
            };
            tell(cx, async move |clients| {
                clients.settings.put_rule(rule).await
            });
        },
    );
    SettingItem::new("作業フォルダーの確認を省略", field).description(
        "作業フォルダーでの読み取り・検索・編集・コマンド実行を、確認せずに許可します。",
    )
}

/// One rule: what it decides, and the way to take it back.
fn rule_row(rule: &w::Rule, snapshot: &w::Snapshot) -> SettingItem {
    let mut offered = snapshot
        .devices
        .iter()
        .flat_map(|device| &device.capabilities)
        .filter_map(|entry| entry.capability.as_option());
    let declared = offered.find(|tool| tool.name == rule.operation && !tool.title.is_empty());
    let label = rule_label(rule, declared.map(|tool| tool.title.as_str()));
    let (tone, effect) = match rule.effect.as_known().unwrap_or_default() {
        RuleEffect::Allow => (TagVariant::Success, "許可"),
        RuleEffect::Ask => (TagVariant::Warning, "確認"),
        RuleEffect::Deny | RuleEffect::Unspecified => (TagVariant::Danger, "拒否"),
    };
    let rule = Rc::new(rule.clone());
    let detail = label.clone();
    let field = SettingField::render(move |_, _, _| {
        let detail = detail.clone();
        let button = button(format!("rule-{}", rule.id), &detail, "解除")
            .danger()
            .on_click(on(&rule, move |rule, cx| {
                let rule = rule.clone();
                confirm(
                    "ルールを解除しますか？",
                    detail.clone(),
                    "解除する",
                    cx,
                    move |cx| {
                        forget(&rule, cx);
                    },
                );
            }));
        let effect = pill(tone, effect);
        div().h_flex().gap_2().child(effect).child(button)
    });
    SettingItem::new(label, field)
}

/// Forgets a rule, so what it decided is asked about again.
fn forget(rule: &w::Rule, cx: &App) {
    let id = w::Id {
        id: rule.id.clone(),
        ..Default::default()
    };
    tell(cx, async move |clients| {
        clients.settings.delete_rule(id).await
    });
}

/// How a rule reads. `title` is what a device calls the operation, where one
/// declares it; a capability nothing declares any more keeps its own name.
fn rule_label(rule: &w::Rule, title: Option<&str>) -> String {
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

impl Editor for w::Rule {
    fn title(&self) -> SharedString {
        "ルールを追加".into()
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        form.line("操作名", "例: work.* / plugin.*", |rule| {
            &mut rule.operation
        });
        form.line(
            "対象のパターン",
            "任意。例: src/** / *.env",
            |rule| &mut rule.pattern,
        );
        form.line(
            "相手",
            "任意。例: mcp/接続ID。空ならすべての相手。",
            |rule| &mut rule.receiver,
        );
        form.one_of("効果", "", EFFECTS, |rule| &mut rule.effect);
    }

    fn save(&self, cx: &App) -> Answer<()> {
        let rule = self.clone();
        order(cx, async move |clients| {
            clients.settings.put_rule(rule).await
        })
    }
}

impl Editor for w::Policy {
    fn title(&self) -> SharedString {
        "自動モードの判断基準".into()
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        form.lines(
            "判断の基準",
            "自動モードのとき、この文に照らして操作の安全を判断します。",
            6,
            |policy| &mut policy.text,
        );
    }

    fn save(&self, cx: &App) -> Answer<()> {
        let policy = self.clone();
        order(cx, async move |clients| {
            clients.settings.put_policy(policy).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rule reads as the title a connected device gives its operation, and as
    /// the operation itself when nothing declares it.
    #[test]
    fn a_rule_reads_as_its_operation_and_what_it_narrows() {
        let rule = w::Rule {
            operation: "plugin.foo.click".to_owned(),
            pattern: "src/**".to_owned(),
            receiver: "mcp/one".to_owned(),
            arguments_json: r#"{"times":1}"#.to_owned(),
            ..Default::default()
        };
        for (title, expected) in [
            (None, r#"mcp/one: plugin.foo.click(src/**) {"times":1}"#),
            (Some("クリック"), r#"mcp/one: クリック(src/**) {"times":1}"#),
        ] {
            assert_eq!(rule_label(&rule, title), expected);
        }
        let loose = w::Rule {
            operation: "work.*".to_owned(),
            ..Default::default()
        };
        assert_eq!(rule_label(&loose, None), "work.*");
    }
}
