//! The controls a page puts in its rows.

use crate::ui::{
    dropdown::{Choice, Picker},
    opener,
};
use gpui::{
    App, ClickEvent, IntoElement, ParentElement as _, PathPromptOptions, SharedString, Styled as _,
    Window,
    component::{
        button::Button,
        menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
        setting::{SettingField, SettingItem},
    },
    div, px,
};
use std::{path::PathBuf, rc::Rc};

/// A click that does something with `thing`.
pub(super) fn on<T: 'static>(
    thing: &Rc<T>,
    act: impl Fn(&T, &mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let thing = thing.clone();
    move |_, _, cx| act(&thing, cx)
}

/// A button in the row of `name`. Other rows have one that says the same, so what
/// is read out names the row, too.
pub(super) fn button(id: impl Into<SharedString>, name: &str, label: &'static str) -> Button {
    Button::new(id.into())
        .label(label)
        .accessibility_label(format!("{name}: {label}"))
}

/// A row with one button.
pub(super) fn action(
    title: impl Into<SharedString>,
    label: &'static str,
    act: impl Fn(&mut App) + 'static,
) -> SettingItem {
    let title = title.into();
    let (name, act) = (title.clone(), Rc::new(act));
    let field = SettingField::render(move |_, _, _| {
        let act = act.clone();
        button(name.clone(), &name, label).on_click(move |_, _, cx| act(cx))
    });
    SettingItem::new(title, field)
}

/// A row with a choice between the few values `choices` names.
pub(super) fn choice<T: Copy + PartialEq + 'static>(
    title: &'static str,
    choices: &'static [(&'static str, T)],
    now: impl Fn(&App) -> T + 'static,
    choose: impl Fn(T, &mut App) + 'static,
) -> SettingItem {
    let choose = Rc::new(choose);
    let field = SettingField::render(move |_, _, cx| {
        let now = now(cx);
        let chosen = choices.iter().find(|(_, value)| *value == now);
        let labels = choices.iter().map(|(label, _)| (*label).to_owned());
        let choose = choose.clone();
        div().w(px(180.)).child(Picker {
            id: title.into(),
            selected: chosen.map_or("", |(label, _)| label).to_owned(),
            placeholder: title,
            choices: labels.map(Choice::plain).collect(),
            on_select: move |label: &String, _: &mut Window, cx: &mut App| {
                if let Some((_, value)) = choices.iter().find(|(name, _)| label == name) {
                    choose(*value, cx);
                }
            },
        })
    });
    SettingItem::new(title, field)
}

/// What can be done with `name` besides what its row shows, behind one button.
/// `id` tells it from another thing of that name.
pub(super) fn more<F: Fn() -> Vec<PopupMenuItem> + 'static>(
    id: &str,
    name: &str,
    commands: F,
) -> impl IntoElement + use<F> {
    opener(format!("more-{id}"))
        .label("…")
        .accessibility_label(format!("{name} の操作"))
        .dropdown_menu(move |menu, _, _| commands().into_iter().fold(menu, PopupMenu::item))
}

/// What the system's picker is asked for.
#[derive(Clone, Copy)]
pub(super) enum Pick {
    File,
    Folder,
}

/// Asks the system for a file or a folder.
pub(super) fn pick(
    wanted: Pick,
    prompt: &'static str,
    cx: &App,
    picked: impl FnOnce(PathBuf, &mut App) + 'static,
) {
    let folder = matches!(wanted, Pick::Folder);
    let answer = cx.prompt_for_paths(PathPromptOptions {
        files: !folder,
        directories: folder,
        multiple: false,
        prompt: Some(prompt.into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(mut paths))) = answer.await
            && let Some(path) = paths.pop()
        {
            cx.update(|cx| picked(path, cx));
        }
    })
    .detach();
}
