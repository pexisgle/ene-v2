//! Confirmation shared by settings changes that remove data or broaden access.

use super::{Action, Context, GpuiWindow, Icon, Theme, Window, icon};
use crate::ui::{
    theme::radius,
    widgets::{ButtonStyle, Tone, pill_button},
};
use gpui::base::StyledExt as _;
use gpui::component::{WindowExt, dialog::DialogEntrance};
use gpui::prelude::*;
use gpui::{SharedString, div, px};
use std::{cell::Cell, rc::Rc};

pub(crate) struct Confirmation {
    title: &'static str,
    label: &'static str,
    icon: Icon,
    subject: Option<SharedString>,
    detail: Option<SharedString>,
}

impl Confirmation {
    pub(crate) fn new(title: &'static str, label: &'static str, icon: Icon) -> Self {
        Self {
            title,
            label,
            icon,
            subject: None,
            detail: None,
        }
    }

    pub(crate) fn delete(title: &'static str, name: impl Into<SharedString>) -> Self {
        Self::new(title, "削除する", Icon::Trash).subject(name)
    }

    pub(crate) fn subject(mut self, name: impl Into<SharedString>) -> Self {
        self.subject = Some(name.into());
        self
    }

    pub(crate) fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        let detail = detail.into();
        self.detail = (!detail.is_empty()).then_some(detail);
        self
    }
    fn heading(&self, theme: &Theme) -> gpui::Div {
        div()
            .h_flex()
            .gap(px(12.))
            .child(
                div()
                    .flex_none()
                    .size(px(36.))
                    .rounded(radius::large())
                    .bg(theme.danger_soft)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(self.icon, 18., theme.danger_fg)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(18.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.ink)
                    .child(self.title),
            )
    }

    fn body(&self, theme: &Theme) -> gpui::Div {
        div()
            .w_full()
            .v_flex()
            .gap(px(4.))
            .when_some(self.subject.clone(), |body, subject| {
                body.child(
                    div()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_sm()
                        .text_color(theme.ink)
                        .child(subject),
                )
            })
            .when_some(self.detail.clone(), |body, detail| {
                body.child(
                    div()
                        .text_sm()
                        .line_height(px(21.))
                        .text_color(theme.ink_muted)
                        .child(detail),
                )
            })
    }
}

impl Window {
    pub(crate) fn confirm_action(
        &self,
        prompt: Confirmation,
        action: Action,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        let owner = cx.weak_entity();
        // A dialog may render again before it closes. Commit the captured revision once.
        let pending = Cell::new(Some(action));
        let commit = Rc::new(move |cx: &mut gpui::App| {
            if let Some(action) = pending.take() {
                let _closed = owner.update(cx, |owner, cx| owner.apply_settings(action, cx));
            }
        });
        let theme = Theme::strawberry_milk();
        let cancel = cx.focus_handle().tab_stop(true);
        let submit = cx.focus_handle().tab_stop(true);
        let opening = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if opening.replace(false) {
                cancel.focus(window, cx);
            }
            let click = commit.clone();
            let enter = commit.clone();
            let submit_focus = submit.clone();
            dialog
                .centered()
                .entrance(DialogEntrance::Fade)
                .on_ok(move |_, window, cx| {
                    if submit_focus.is_focused(window) {
                        enter(cx);
                    }
                    true
                })
                .w(px(420.))
                .close_button(false)
                .bg(theme.bg_surface)
                .rounded(radius::surface())
                .p(px(22.))
                .title(prompt.heading(&theme))
                .child(prompt.body(&theme))
                .footer(
                    div()
                        .w_full()
                        .h_flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(pill_button(
                            "confirm-cancel",
                            "キャンセル",
                            ButtonStyle::new(Tone::Ghost).track_focus(&cancel),
                            &theme,
                            WindowExt::close_dialog,
                        ))
                        .child(pill_button(
                            "confirm-submit",
                            prompt.label,
                            ButtonStyle::new(Tone::Danger).track_focus(&submit),
                            &theme,
                            move |window, cx| {
                                window.close_dialog(cx);
                                click(cx);
                            },
                        )),
                )
        });
    }
}
