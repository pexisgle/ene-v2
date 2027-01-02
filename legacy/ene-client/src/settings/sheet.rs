//! What is filled in over a page, and the questions asked before something that
//! cannot be undone.

use super::{fields::Fields, over};
use crate::host::Answer;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window,
    base::StyledExt as _,
    component::{
        WindowExt as _,
        alert::Alert,
        button::{Button, ButtonVariant, ButtonVariants as _},
        dialog::{DialogButtonProps, DialogFooter},
    },
    div, px,
};
use std::{rc::Rc, time::Duration};

/// Something the person fills in and saves. It is plain data: its fields show
/// the answers in it and change them where they are.
pub(super) trait Editor: Sized + 'static {
    fn title(&self) -> SharedString;

    /// Lists the fields, as the answers there are now ask for them.
    fn fields(form: &mut Fields<'_, '_, Self>);

    /// Does what follows from the answers there are now: called when the sheet
    /// opens, and after every change of one.
    fn changed(&mut self, _: &mut Context<Sheet<Self>>) {}

    /// Saves the answers. The host is who checks them.
    fn save(&self, cx: &App) -> Answer<()>;
}

/// An editor on the screen. It stays open until what it holds is saved, so
/// nothing typed is lost to a refusal.
pub(super) struct Sheet<E> {
    editor: E,
    saving: bool,
    /// Why what was asked last was not done.
    refused: Option<SharedString>,
}

/// Opens `editor` over the page until it is saved or given up.
pub(super) fn edit<E: Editor>(editor: E, cx: &mut App) {
    over(cx, |window, cx| {
        let sheet = cx.new(|cx| Sheet::new(editor, cx));
        window.open_dialog(cx, move |dialog, _, cx| {
            let now = sheet.read(cx);
            let save = |sheet: &Entity<Sheet<E>>| {
                let sheet = sheet.clone();
                move |window: &mut Window, cx: &mut App| {
                    sheet.update(cx, |sheet, cx| sheet.save(window, cx));
                }
            };
            let (by_key, by_button) = (save(&sheet), save(&sheet));
            dialog
                .title(now.editor.title())
                .w(px(600.))
                .overlay_closable(false)
                .child(sheet.clone())
                .on_ok(move |_, window, cx| {
                    by_key(window, cx);
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("sheet-cancel")
                                .label("キャンセル")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("sheet-save")
                                .primary()
                                .label("保存")
                                .loading(now.saving)
                                .on_click(move |_, window, cx| by_button(window, cx)),
                        ),
                )
        });
    });
}

impl<E: Editor> Sheet<E> {
    pub(super) fn new(mut editor: E, cx: &mut Context<Self>) -> Self {
        editor.changed(cx);
        Self {
            editor,
            saving: false,
            refused: None,
        }
    }

    /// Changes the answers as the person says, which leaves the last refusal
    /// behind.
    pub(super) fn change(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut E, &mut Context<Self>),
    ) {
        self.refused = None;
        self.go_on(cx, change);
    }

    fn go_on(&mut self, cx: &mut Context<Self>, act: impl FnOnce(&mut E, &mut Context<Self>)) {
        act(&mut self.editor, cx);
        self.editor.changed(cx);
        cx.notify();
    }

    fn save(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.saving = true;
        self.refused = None;
        let saved = self.editor.save(cx);
        cx.spawn_in(window, async move |sheet, cx| {
            let saved = saved.await;
            // A sheet that was given up has nothing to close.
            let _gone = sheet.update_in(cx, |sheet, window, cx| {
                sheet.saving = false;
                sheet.refused = saved.err();
                if sheet.refused.is_none() {
                    window.close_dialog(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// Fills in what the host answers, or says on the sheet why it did not. Dropping
/// the task drops the answer.
pub(super) fn fill<E: Editor, T: 'static>(
    answer: Answer<T>,
    cx: &Context<Sheet<E>>,
    fill: impl FnOnce(&mut E, T, &mut Context<Sheet<E>>) + 'static,
) -> Task<()> {
    cx.spawn(async move |sheet, cx| {
        let answer = answer.await;
        let _gone = sheet.update(cx, |sheet, cx| match answer {
            Ok(answer) => sheet.go_on(cx, |editor, cx| fill(editor, answer, cx)),
            Err(reason) => {
                sheet.refused = Some(reason);
                cx.notify();
            }
        });
    })
}

/// Goes on with the editor after a while. Dropping the task calls it off.
pub(super) fn later<E: Editor>(
    wait: Duration,
    cx: &Context<Sheet<E>>,
    then: impl FnOnce(&mut E, &mut Context<Sheet<E>>) + 'static,
) -> Task<()> {
    let waited = cx.background_executor().timer(wait);
    cx.spawn(async move |sheet, cx| {
        waited.await;
        let _gone = sheet.update(cx, |sheet, cx| sheet.go_on(cx, then));
    })
}

impl<E: Editor> Render for Sheet<E> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let refused = self.refused.clone();
        div()
            .v_flex()
            .gap_4()
            .child(Fields::of(&mut self.editor, window, cx))
            .children(refused.map(|reason| Alert::error("sheet-refused", reason)))
    }
}

/// Asks before something that cannot be undone, and does it on a yes.
pub(super) fn confirm(
    question: &'static str,
    detail: impl Into<SharedString>,
    yes: &'static str,
    cx: &mut App,
    act: impl Fn(&mut App) + 'static,
) {
    let (detail, act) = (detail.into(), Rc::new(act));
    over(cx, move |window, cx| {
        window.open_alert_dialog(cx, move |alert, _, _| {
            let act = act.clone();
            alert
                .title(question)
                .description(detail.clone())
                .button_props(
                    DialogButtonProps::default()
                        .ok_text(yes)
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    act(cx);
                    true
                })
        });
    });
}
