//! What a person can do besides talking.

use super::Pod;
use crate::{
    desktop::{Action, Desk},
    preferences::Avatar,
    sound::Mode,
    ui::{icons::Icon, opener},
};
use gpui::{
    Anchor, ClickEvent, Context, DismissEvent, FocusHandle, Focusable as _, IntoElement,
    Styled as _, Window,
    component::{
        menu::{PopupMenu, PopupMenuItem},
        popover::Popover,
    },
    prelude::FluentBuilder as _,
};

impl Pod {
    pub(super) fn menu_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let button = opener("menu")
            .rounded_full()
            .icon(Icon::Menu)
            .accessibility_label("メニュー");
        let open = cx.listener(|pod, open: &bool, window, cx| {
            if *open {
                // The popover looked for the menu before there was one.
                pod.open_menu(window, cx).focus(window, cx);
            } else {
                pod.menu = None;
                cx.notify();
            }
        });
        Popover::new("menu-popover")
            .appearance(false)
            .overlay_closable(false)
            .anchor(Anchor::BottomRight)
            .trigger(button)
            .open(self.menu.is_some())
            .on_open_change(open)
            .when_some(self.menu.as_ref(), |popover, (menu, _)| {
                let shown = menu.clone();
                popover
                    .track_focus(&menu.focus_handle(cx))
                    .content(move |_, _, _| shown.clone())
            })
    }

    /// Returns where the keys go while it is open.
    pub(super) fn open_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> FocusHandle {
        let pod = cx.entity();
        let item = |label: String, action: Action| {
            let pod = pod.clone();
            PopupMenuItem::new(label).on_click(move |_: &ClickEvent, window, cx| {
                pod.update(cx, |pod, cx| pod.act(action.clone(), window, cx));
            })
        };
        let desk = Desk::of(cx);
        let mode = desk.ears.mode();
        let preferences = desk.preferences.get();
        let companions = &self.host.read(cx).snapshot.companions;
        let companions = companions
            .iter()
            .map(|companion| {
                item(companion.name.clone(), Action::Select(companion.id.clone()))
                    .checked(companion.id == self.companion)
            })
            .collect::<Vec<_>>();
        let switches = [
            ("履歴を表示", self.history, Action::ToggleHistory),
            ("マイクの自動検出", mode.automatic(), Action::ToggleAutoMic),
            (
                "マイクをミュート",
                mode == Mode::Muted,
                Action::ToggleMicMute,
            ),
            ("読み上げ", preferences.speaker, Action::ToggleSpeaker),
        ];
        let switches =
            switches.map(|(label, on, action)| item(label.to_owned(), action).checked(on));
        let current = preferences.avatar(&self.companion).size;
        let sizes = Avatar::SIZES
            .map(|size| item(format!("{size}%"), Action::Resize(size)).checked(size == current));
        let sizes = desk.overlay.available().then_some(sizes);
        drop(preferences);
        let sizes = sizes.map(|sizes| {
            PopupMenu::build(window, cx, |menu, _, _| {
                sizes.into_iter().fold(menu, PopupMenu::item)
            })
        });
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            let menu = companions.into_iter().fold(menu, PopupMenu::item);
            let menu = menu.separator();
            let menu = switches.into_iter().fold(menu, PopupMenu::item).separator();
            let menu = match sizes {
                Some(sizes) => menu
                    .item(PopupMenuItem::submenu("アバターの大きさ", sizes))
                    .item(
                        item("アバターの位置を戻す".to_owned(), Action::Center)
                            .icon(Icon::Crosshair),
                    )
                    .separator(),
                None => menu,
            };
            menu.item(item("設定を開く".to_owned(), Action::Settings).icon(Icon::Settings))
                .item(item("会話を隠す".to_owned(), Action::Hide).icon(Icon::Minimize2))
        });
        let closed = cx.subscribe(&menu, |pod, _, _: &DismissEvent, cx| {
            pod.menu = None;
            cx.notify();
        });
        let focus = menu.focus_handle(cx);
        self.menu = Some((menu, closed));
        cx.notify();
        focus
    }
}
