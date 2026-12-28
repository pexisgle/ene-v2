//! `モデル割り当て`: which model serves which role.
//!
//! The host's table answers for every companion that says nothing of its own, and
//! each companion has a table of the roles it may serve itself.

mod assign;

use super::{
    Page,
    controls::{action, button, choice, on},
    heed, host, open,
    sheet::edit,
    tell,
};
use crate::{host::Host, ui::icons::Icon};
use assign::{AssignForm, assign};
use ene_rpc::{self as w, ResourceLevel, model_selection::Role};
use gpui::{
    App, ParentElement as _, Styled as _,
    base::StyledExt as _,
    component::setting::{SettingField, SettingGroup, SettingItem},
    div,
};
use std::rc::Rc;

pub(super) fn groups(cx: &App) -> Vec<SettingGroup> {
    let host = host(cx);
    let mut connections = host.settings.connections.iter();
    if !connections.any(|connection| connection.enabled && connection.model().is_some()) {
        let open = action(
            "モデルの提供元がありません",
            "提供元を開く",
            |cx| {
                open(Page::Providers, cx);
            },
        );
        let hint = "モデルを貸してくれるサービスを追加するか、登録済みのものを有効にしてください。";
        return vec![SettingGroup::new().item(open.description(hint))];
    }
    let shared = table(None, host)
        .title("既定のモデル")
        .description("コンパニオンが自分で決めていない用途に使います。");
    let own = host.snapshot.companions.iter().map(|companion| {
        table(Some(companion), host)
            .title(format!("{} のモデル", companion.name))
            .description("このコンパニオンだけの指定です。")
    });
    let tables = std::iter::once(shared).chain(own);
    tables.chain([resources(host)]).collect()
}

/// Who serves the roles of `owner`, or of every companion that says nothing of
/// its own.
fn table(owner: Option<&w::Companion>, host: &Host) -> SettingGroup {
    let listed = Role::ASSIGNABLE.iter().copied();
    let listed = listed.filter(|role| owner.is_none() || role.personal());
    SettingGroup::new().items(listed.map(|role| row(owner, role, host)))
}

fn row(owner: Option<&w::Companion>, role: Role, host: &Host) -> SettingItem {
    let shared = &host.settings.assignments.models;
    let own = owner.map_or(shared, |companion| &companion.models);
    let served = summary(&host.settings.connections, own, shared, role);
    let assigned = own.iter().any(|model| model.role == role);
    let owner = owner.map_or_else(String::new, |companion| companion.id.clone());
    let place = Rc::new((owner, role));
    let Face { label, icon, .. } = face(role);
    let field = SettingField::render(move |_, _, _| {
        let id = |act: &str| format!("{act}-{}-{role:?}", place.0);
        let verb = if assigned {
            "変更"
        } else {
            "割り当てる"
        };
        let edit = button(id("assign"), label, verb).icon(icon).on_click(on(
            &place,
            |(owner, role), cx| {
                edit(AssignForm::new(owner, *role, cx), cx);
            },
        ));
        let release =
            button(id("release"), label, "解除").on_click(on(&place, |(owner, role), cx| {
                heed(assign(owner, *role, None, cx), cx);
            }));
        let release = assigned.then_some(release);
        div().h_flex().gap_2().child(edit).children(release)
    });
    SettingItem::new(label, field).description(served)
}

/// Who serves `role` where the assignments are `own`: a role left to the host's
/// says so, and one another role stands in for says which.
fn summary(
    connections: &[w::Connection],
    own: &[w::ModelSelection],
    host: &[w::ModelSelection],
    role: Role,
) -> String {
    let Some(selection) = role.serving(own, host) else {
        return "未割り当て".to_owned();
    };
    let id = &selection.connection_id;
    let connection = connections.iter().find(|connection| connection.id == *id);
    let serving = selection.role.as_known().unwrap_or(role);
    let said = if serving == role {
        let provider = connection.map_or(id, |connection| &connection.name);
        format!("{provider} / {}", selection.model)
    } else {
        format!("{}モデルを使用", face(serving).label)
    };
    if own.contains(selection) {
        said
    } else {
        format!("既定: {said}")
    }
}

/// What a role shows wherever it is listed or edited.
pub(super) struct Face {
    pub(super) label: &'static str,
    icon: Icon,
    description: &'static str,
}

pub(super) const fn face(role: Role) -> Face {
    let (label, icon, description) = match role {
        Role::Dialogue => ("対話", Icon::MessageCircle, "会話の返答を担当します。"),
        Role::QuickReply => (
            "即答",
            Icon::Gauge,
            "話しかけた直後の短い返答を担当します。軽量なモデルと推論オフがおすすめです。未割り当てなら使いません。",
        ),
        Role::Work => (
            "作業",
            Icon::SlidersVertical,
            "調査やファイル操作などの作業を担当します。",
        ),
        Role::Perception => ("知覚", Icon::Eye, "画面の変化を読み取ります。"),
        Role::Reflection => (
            "記憶の整理",
            Icon::BookUser,
            "会話の圧縮と記憶の整理を担当します。",
        ),
        Role::Policy => (
            "安全判定",
            Icon::Shield,
            "操作を実行してよいかを判定します。",
        ),
        Role::Embedding => ("埋め込み", Icon::Search, "記憶の検索に使います。"),
        Role::Synthesis => ("音声合成", Icon::Volume2, "返答を読み上げます。"),
        Role::Transcription => ("音声認識", Icon::Mic, "話しかけた声を文字にします。"),
        Role::Unspecified => ("未指定", Icon::Plug, ""),
    };
    Face {
        label,
        icon,
        description,
    }
}

const LEVELS: &[(&str, ResourceLevel)] = &[
    ("控えめ（おすすめ）", ResourceLevel::Light),
    ("標準", ResourceLevel::Standard),
    ("積極", ResourceLevel::Generous),
];

/// How much of its machine the models the host runs itself may take.
fn resources(host: &Host) -> SettingGroup {
    let level = host.settings.assignments.resource_level;
    let level = level.as_known().unwrap_or_default();
    let meaning = match level {
        ResourceLevel::Light => {
            "普段使いのアプリ程度。常駐するモデルは CPU で小さく、GPU は使うときだけ短時間使います。"
        }
        ResourceLevel::Standard => {
            "常駐するモデルにも GPU を少し使い、使い終わったモデルを 10 分保ちます。"
        }
        ResourceLevel::Generous => {
            "大きなモデルを優先します。ゲームなど他の重い作業と同時に使うときは向きません。"
        }
    };
    let choose = |level: ResourceLevel, cx: &mut App| {
        let assignments = w::Assignments {
            resource_level: level.into(),
            ..(*self::host(cx).settings.assignments).clone()
        };
        tell(cx, async move |clients| {
            clients.settings.put_assignments(assignments).await
        });
    };
    let level = choice("ホストで動かすモデルの資源", LEVELS, move |_| level, choose);
    SettingGroup::new().item(level.description(meaning))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row says who serves the role: its own model, the host's as 「既定」, or
    /// the role that stands in when nothing names one.
    #[test]
    fn a_row_says_who_serves_the_role_and_who_decided_it() {
        let connections = [w::Connection {
            id: "cloud".into(),
            name: "クラウド".into(),
            ..Default::default()
        }];
        let serves = |role: Role, model: &str| w::ModelSelection {
            role: role.into(),
            connection_id: "cloud".into(),
            model: model.into(),
            ..Default::default()
        };
        let host = [serves(Role::Dialogue, "big"), serves(Role::Work, "worker")];
        let own = [serves(Role::Synthesis, "voice")];
        for (own, role, expected) in [
            (own.as_slice(), Role::Synthesis, "クラウド / voice"),
            (&own, Role::Work, "既定: クラウド / worker"),
            (&own, Role::Reflection, "既定: 対話モデルを使用"),
            // The quick reply never borrows another role's model.
            (&own, Role::QuickReply, "未割り当て"),
            // The host's own table has nobody to leave a role to.
            (&host, Role::Dialogue, "クラウド / big"),
            (&host, Role::Reflection, "対話モデルを使用"),
        ] {
            assert_eq!(summary(&connections, own, &host, role), expected);
        }
    }
}
