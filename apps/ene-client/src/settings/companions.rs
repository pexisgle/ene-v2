//! `コンパニオン`: who lives with the person, and the files that carry one
//! elsewhere.

mod files;
mod form;

use super::{
    controls::{Pick, action, button, more, on, pick},
    host,
    sheet::{confirm, edit},
    tell,
};
use crate::{network::Clients, ui::icons::Icon};
use anyhow::Result;
use ene_rpc as w;
use files::{Export, import};
use form::CompanionForm;
use gpui::{
    App, ParentElement as _, SharedString, Styled as _,
    base::StyledExt as _,
    component::{
        menu::PopupMenuItem,
        setting::{SettingField, SettingGroup, SettingItem},
        switch::Switch,
    },
    div,
};
use std::rc::Rc;

pub(super) fn groups(cx: &App) -> Vec<SettingGroup> {
    let companions = host(cx).snapshot.companions.iter();
    let create = action("新しいコンパニオン", "作る", |cx| {
        // Until it is given a body of its own, it borrows one that is there.
        let mut dressed = host(cx).snapshot.companions.iter();
        let dressed = dressed.find(|companion| !companion.avatar.is_empty());
        let companion = w::Companion {
            avatar: dressed.map_or_else(String::new, |other| other.avatar.clone()),
            ..Default::default()
        };
        edit(CompanionForm::new(companion, cx), cx);
    });
    let take_in = action(
        "書き出したファイルから迎える",
        "ファイルを選ぶ",
        |cx| {
            pick(
                Pick::File,
                "コンパニオンのファイルを選ぶ",
                cx,
                |path, cx| {
                    import(path, String::new(), cx);
                },
            );
        },
    );
    vec![
        SettingGroup::new()
            .title("コンパニオン")
            .items(companions.map(|companion| row(companion, cx))),
        SettingGroup::new()
            .title("迎える")
            .item(create.description("名前・性格・姿・声を決めて作ります。"))
            .item(take_in),
    ]
}

/// One companion: whether it lives here, and what can be done with it.
fn row(companion: &w::Companion, cx: &App) -> SettingItem {
    let here = host(cx).here().any(|living| living.id == companion.id);
    let persona = companion.profile.persona.lines().next();
    let persona = persona.unwrap_or_default().to_owned();
    let shown = Rc::new(companion.clone());
    let field = SettingField::render(move |_, _, _| {
        let id = &shown.id;
        let live = Switch::new(SharedString::from(format!("companion-here-{id}")))
            .label("常駐")
            .accessibility_label(format!("{} をこの端末に常駐させる", shown.name))
            .checked(here)
            .on_change({
                let shown = shown.clone();
                move |here, _, cx| {
                    let device = here.then(|| host(cx).device.clone());
                    let (device, id) = (device.unwrap_or_default(), shown.id.clone());
                    tell(cx, async move |clients| live(&clients, id, device).await);
                }
            });
        let change = button(format!("companion-edit-{id}"), &shown.name, "編集").on_click(on(
            &shown,
            |companion, cx| {
                edit(CompanionForm::new(companion.clone(), cx), cx);
            },
        ));
        let menu = shown.clone();
        div()
            .h_flex()
            .gap_2()
            .child(live)
            .child(change)
            .child(more(id, &shown.name, move || commands(&menu)))
    });
    SettingItem::new(companion.name.clone(), field).description(persona)
}

/// Has a companion live on `device`, or nowhere without one.
async fn live(clients: &Clients, companion: String, device: String) -> Result<()> {
    let place = w::ActivationRequest {
        device_id: device,
        companion_id: companion,
        ..Default::default()
    };
    clients.device.activate(place).await?;
    Ok(())
}

fn commands(companion: &Rc<w::Companion>) -> Vec<PopupMenuItem> {
    let copy = PopupMenuItem::new("複製").icon(Icon::Copy);
    let replace = PopupMenuItem::new("ファイルの内容で上書き").icon(Icon::Upload);
    let export = PopupMenuItem::new("書き出し").icon(Icon::Download);
    let delete = PopupMenuItem::new("削除").icon(Icon::Trash).danger();
    vec![
        copy.on_click(on(companion, |companion, cx| {
            edit(CompanionForm::new(copy_of(companion), cx), cx);
        })),
        replace.on_click(on(companion, overwrite)),
        export.on_click(on(companion, |companion, cx| {
            edit(Export::of(companion), cx)
        })),
        delete.on_click(on(companion, |companion, cx| {
            let id = w::Id {
                id: companion.id.clone(),
                ..Default::default()
            };
            let detail = format!("{} を削除します。元に戻せません。", companion.name);
            confirm(
                "コンパニオンを削除しますか？",
                detail,
                "削除する",
                cx,
                move |cx| {
                    let id = id.clone();
                    tell(cx, async move |clients| {
                        clients.state.delete_companion(id).await
                    });
                },
            );
        })),
    ]
}

/// Another companion that starts out as `companion` is.
fn copy_of(companion: &w::Companion) -> w::Companion {
    w::Companion {
        id: String::new(),
        revision: 0,
        name: format!("{} のコピー", companion.name),
        ..companion.clone()
    }
}

/// Has a companion take on what a file holds, once the person agreed to it.
fn overwrite(companion: &w::Companion, cx: &mut App) {
    let (id, name) = (companion.id.clone(), companion.name.clone());
    pick(
        Pick::File,
        "コンパニオンのファイルを選ぶ",
        cx,
        move |path, cx| {
            confirm(
                "このコンパニオンを上書きしますか？",
                format!(
                    "{name} の性格・姿・声を、選んだファイルの内容で置き換えます。元に戻せません。"
                ),
                "上書きする",
                cx,
                move |cx| import(path.clone(), id.clone(), cx),
            );
        },
    );
}
