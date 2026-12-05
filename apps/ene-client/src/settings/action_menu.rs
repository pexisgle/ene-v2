//! Infrequent actions for one settings row.

use super::{widgets, *};
use gpui::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui::{Anchor, SharedString};
use std::rc::Rc;

type MenuHandler = dyn Fn(&mut GpuiWindow, &mut App);

pub(super) struct Command {
    label: &'static str,
    icon: Icon,
    enabled: bool,
    press: Rc<MenuHandler>,
}

impl Command {
    pub(super) fn new(
        label: &'static str,
        icon: Icon,
        cx: &Context<Window>,
        press: impl Fn(&mut Window, &mut GpuiWindow, &mut Context<Window>) + 'static,
    ) -> Self {
        Self {
            label,
            icon,
            enabled: true,
            press: Rc::new(widgets::deferred(cx, press)),
        }
    }

    pub(super) fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    fn item(&self) -> PopupMenuItem {
        let press = self.press.clone();
        PopupMenuItem::new(self.label)
            .icon(self.icon)
            .disabled(!self.enabled)
            .on_click(move |_, window, cx| {
                // Let the menu restore focus before the action opens an editor or a confirmation.
                let press = press.clone();
                window.defer(cx, move |window, cx| press(window, cx));
            })
    }
}

pub(super) fn menu(id: String, label: String, commands: Vec<Command>) -> AnyElement {
    let label = SharedString::from(label);
    Button::new(id)
        .ghost()
        .small()
        .size(px(32.))
        .icon(Icon::Ellipsis)
        .accessibility_label(label.clone())
        .tooltip(label)
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            for command in &commands {
                if command.icon == Icon::Trash {
                    menu = menu.separator();
                }
                menu = menu.item(command.item());
            }
            menu.min_w(px(172.))
        })
        .into_any_element()
}
