//! The character list of `コンパニオン`: registered materials a companion can
//! copy from. They never change, so a row only names its parts and deletes.

use super::*;

/// One character card: its name, the parts it holds and its menu.
pub(super) fn row(character: &w::Character, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let parts = [
        (character.profile.is_set(), "心"),
        (!character.avatar.is_empty(), "姿"),
        (!character.voices.is_empty(), "声"),
    ]
    .into_iter()
    .filter_map(|(present, name)| present.then_some(name))
    .collect::<Vec<_>>()
    .join("・");
    let identity = div()
        .flex_1()
        .min_w_0()
        .v_flex()
        .gap(px(2.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .truncate()
                .child(character.name.clone()),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .truncate()
                .child(parts),
        );
    let row = div()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .h_flex()
        .gap(px(12.))
        .child(identity)
        .child(action_menu::menu(
            format!("character-actions-{}", character.id),
            format!("{}の操作", character.name),
            vec![delete_button(character, cx)],
        ));
    widgets::card(theme).child(row).into_any_element()
}

/// Deletes the character once the confirmation card is answered. Companions
/// that copied from it keep their copies.
fn delete_button(character: &w::Character, cx: &Context<Window>) -> action_menu::Command {
    let id = character.id.clone();
    let name = character.name.clone();
    action_menu::Command::new(
        "キャラクターを削除",
        Icon::Trash,
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("キャラクターを削除しますか？", name.clone()),
                Action::DeleteCharacter(w::Id {
                    id: id.clone(),
                    ..Default::default()
                }),
                gpui,
                cx,
            );
        },
    )
}
