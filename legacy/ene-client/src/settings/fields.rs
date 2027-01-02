//! The form of an editor, listed field by field.

use super::{
    controls::{Pick, pick},
    declared::{self, Declared},
    sheet::{Editor, Sheet},
};
use crate::ui::{
    dropdown::{Choice, Picker},
    folded,
};
use ene_rpc::{self as w, setting_field::Type};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Subscription, Window,
    base::{StyledExt as _, input::InputBaseState},
    component::{
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        collapsible::Collapsible,
        form::{Field, Form, field},
        input::{Input, InputEvent, InputModeKind, InputState, Textarea, TextareaState},
    },
    div,
};

/// Where an editor keeps one of its answers.
type At<E, V> = fn(&mut E) -> &mut V;

/// The fields of an editor, listed for the answers it holds now.
///
/// A field is told where its answer is. It shows what is there, and what is
/// typed or picked goes there, so no editor knows a control.
pub(super) struct Fields<'a, 'b, E> {
    pub(super) editor: &'a mut E,
    window: &'a mut Window,
    pub(super) cx: &'a mut Context<'b, Sheet<E>>,
    form: Form,
}

/// An answer a person types as text.
pub(super) trait Typed: Clone + PartialEq + 'static {
    fn text(&self) -> String;
    fn read(text: &str) -> Self;
}

impl Typed for String {
    fn text(&self) -> String {
        self.clone()
    }

    fn read(text: &str) -> Self {
        text.trim().to_owned()
    }
}

/// One entry on each line.
impl Typed for Vec<String> {
    fn text(&self) -> String {
        self.join("\n")
    }

    fn read(text: &str) -> Self {
        let lines = text.lines().map(str::trim);
        lines
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// One `NAME=VALUE` on each line. A header may be typed as `Name: value`, since a
/// name holds neither sign.
impl Typed for w::SettingValues {
    fn text(&self) -> String {
        let mut lines: Vec<String> = self
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        lines.sort_unstable();
        lines.join("\n")
    }

    fn read(text: &str) -> Self {
        let named = |line: String| {
            let (name, value) = line.split_once(['=', ':']).unwrap_or((&line, ""));
            (name.trim().to_owned(), value.trim().to_owned())
        };
        Vec::read(text).into_iter().map(named).collect()
    }
}

/// A text control, and the answer it and the editor last agreed on.
struct Bound<M: InputModeKind, V> {
    input: Entity<InputBaseState<M>>,
    agreed: V,
    _typing: Subscription,
}

impl<'a, 'b, E: Editor> Fields<'a, 'b, E> {
    /// The form of `editor` as it is now.
    pub(super) fn of(
        editor: &'a mut E,
        window: &'a mut Window,
        cx: &'a mut Context<'b, Sheet<E>>,
    ) -> Form {
        let form = Form::vertical();
        let mut fields = Self {
            editor,
            window,
            cx,
            form,
        };
        E::fields(&mut fields);
        fields.form
    }

    fn add(&mut self, field: Field) {
        self.form = std::mem::take(&mut self.form).child(field);
    }

    /// One line of text.
    pub(super) fn line(&mut self, label: &'static str, note: &'static str, at: At<E, String>) {
        let input = self.bind(label, InputState::new, at);
        self.add(named(label, note, Input::new(&input).aria_label(label)));
    }

    /// One line for a credential, which is drawn masked.
    pub(super) fn secret(&mut self, label: &'static str, note: &'static str, at: At<E, String>) {
        let input = self.bind(label, masked, at);
        let input = Input::new(&input).mask_toggle().aria_label(label);
        self.add(named(label, note, input));
    }

    /// Several lines of text, which may stand for a list.
    pub(super) fn lines<V: Typed>(
        &mut self,
        label: &'static str,
        note: &'static str,
        rows: usize,
        at: At<E, V>,
    ) {
        let make = |window: &mut Window, cx: &mut Context<TextareaState>| {
            TextareaState::new(window, cx).auto_grow(rows, 12)
        };
        let area = self.bind(label, make, at);
        self.add(named(label, note, Textarea::new(&area).aria_label(label)));
    }

    /// A line for the path of a file, with the system's picker beside it.
    pub(super) fn file(&mut self, label: &'static str, note: &'static str, at: At<E, String>) {
        let input = self.bind(label, InputState::new, at);
        let sheet = self.cx.entity();
        let id = SharedString::from(format!("pick-{label}"));
        let browse = Button::new(id).label("選ぶ").on_click(move |_, _, cx| {
            let sheet = sheet.clone();
            pick(Pick::File, label, cx, move |path, cx| {
                let path = path.display().to_string();
                sheet.update(cx, |sheet, cx| {
                    sheet.change(cx, |editor, _| *at(editor) = path)
                });
            });
        });
        let input = Input::new(&input).flex_1().aria_label(label);
        let row = div().h_flex().gap_2().child(input).child(browse);
        self.add(named(label, note, row));
    }

    /// Something that is either so or not.
    pub(super) fn flag(&mut self, label: &'static str, note: &'static str, at: At<E, bool>) {
        let on_change = self.cx.listener(move |sheet, on: &bool, _, cx| {
            sheet.change(cx, |editor, _| *at(editor) = *on);
        });
        let flag = Checkbox::new(label)
            .label(label)
            .checked(*at(self.editor))
            .on_change(on_change);
        self.add(named("", note, flag));
    }

    /// One of the few values `choices` names.
    pub(super) fn one_of<V: Copy + PartialEq + 'static>(
        &mut self,
        label: &'static str,
        note: &'static str,
        choices: &'static [(&'static str, V)],
        at: At<E, V>,
    ) {
        let now = *at(self.editor);
        let chosen = choices.iter().find(|(_, value)| *value == now);
        let selected = chosen.map_or("", |(name, _)| *name).to_owned();
        let names = choices
            .iter()
            .map(|(name, _)| Choice::plain((*name).to_owned()));
        self.pick(
            label,
            note,
            names.collect(),
            selected,
            move |editor, name| {
                if let Some((_, value)) = choices.iter().find(|(known, _)| *known == name) {
                    *at(editor) = *value;
                }
            },
        );
    }

    /// One of `choices`, which `chosen` puts where it belongs.
    pub(super) fn pick(
        &mut self,
        label: &'static str,
        note: impl Into<SharedString>,
        choices: Vec<Choice>,
        selected: String,
        chosen: impl Fn(&mut E, &str) + 'static,
    ) {
        let on_select = self.cx.listener(move |sheet, value: &String, _, cx| {
            sheet.change(cx, |editor, _| chosen(editor, value));
        });
        let picker = Picker {
            id: label.into(),
            selected,
            placeholder: label,
            choices,
            on_select,
        };
        self.add(named(label, note, picker));
    }

    /// Something said between the fields.
    pub(super) fn say(&mut self, text: impl Into<SharedString>) {
        self.add(field().child(div().text_sm().child(text.into())));
    }

    /// Something to do before the answers are saved, with what it does beside it.
    pub(super) fn button(
        &mut self,
        label: &'static str,
        note: impl Into<SharedString>,
        act: impl Fn(&mut E, &mut Context<Sheet<E>>) + 'static,
    ) {
        let act = self
            .cx
            .listener(move |sheet, _, _, cx| sheet.change(cx, &act));
        let button = Button::new(label).label(label).on_click(act);
        self.add(named("", note, div().h_flex().child(button)));
    }

    /// Fields that are seldom needed, folded away until they are asked for.
    pub(super) fn fold(&mut self, title: &'static str, inside: impl FnOnce(&mut Self)) {
        let (toggle, open) = folded(title, title, self.window, self.cx);
        let around = std::mem::replace(&mut self.form, Form::vertical());
        if open {
            inside(self);
        }
        let content = std::mem::replace(&mut self.form, around);
        let fold = Collapsible::new()
            .open(open)
            .child(div().h_flex().child(toggle.text()))
            .content(content);
        self.add(field().child(fold));
    }

    /// The settings the host declares, drawn as it describes them.
    pub(super) fn declared(&mut self, at: At<E, Declared>) {
        for setting in at(self.editor).fields.clone().unwrap_or_default() {
            self.setting(setting, at);
        }
    }

    fn setting(&mut self, setting: w::SettingField, at: At<E, Declared>) {
        let id = format!("declared-{}", setting.key);
        let answer = answer_to(at, setting.key.clone());
        let default = SharedString::from(&setting.default_value);
        let label = SharedString::from(&setting.label);
        let control = match setting.r#type.as_known() {
            Some(Type::Choice) => {
                let now = answer(self.editor).clone();
                let choices = setting.choices.iter().map(|choice| Choice {
                    value: choice.value.clone(),
                    label: choice.label.clone(),
                    detail: Some(choice.detail.clone()).filter(|detail| !detail.is_empty()),
                });
                Picker {
                    id: id.into(),
                    selected: if now.is_empty() {
                        setting.default_value.clone()
                    } else {
                        now
                    },
                    placeholder: "選ぶ",
                    choices: choices.collect(),
                    on_select: self.cx.listener(move |sheet, value: &String, _, cx| {
                        sheet.change(cx, |editor, _| answer(editor).clone_from(value));
                    }),
                }
                .into_any_element()
            }
            Some(Type::Object) => {
                let make = |window: &mut Window, cx: &mut Context<TextareaState>| {
                    TextareaState::new(window, cx).rows(3)
                };
                let area = self.bind(id, make, answer);
                Textarea::new(&area).aria_label(label).into_any_element()
            }
            Some(Type::Secret) => {
                let input = self.bind(id, masked, answer);
                let input = Input::new(&input).mask_toggle().aria_label(label);
                input.into_any_element()
            }
            _ => {
                let make = |window: &mut Window, cx: &mut Context<InputState>| {
                    InputState::new(window, cx).placeholder(default)
                };
                let input = self.bind(id, make, answer);
                Input::new(&input).aria_label(label).into_any_element()
            }
        };
        let note = declared::note(&setting);
        self.add(named(setting.label, note, control).required(setting.required));
    }

    /// Ties a text control to the answer at `at`.
    ///
    /// The control is there for as long as it is drawn. It is only filled again
    /// when the answer was changed by something else, so what a person is typing
    /// stays as they typed it.
    fn bind<M: InputModeKind, V: Typed>(
        &mut self,
        id: impl Into<SharedString>,
        make: impl FnOnce(&mut Window, &mut Context<InputBaseState<M>>) -> InputBaseState<M>,
        at: impl Fn(&mut E) -> &mut V + 'static,
    ) -> Entity<InputBaseState<M>> {
        let answer = at(self.editor).clone();
        let sheet = self.cx.entity();
        let bound = self
            .window
            .use_keyed_state(id.into(), self.cx, |window, cx| {
                let input = cx.new(|cx| make(window, cx).default_value(answer.text()));
                let typing =
                    cx.subscribe(&input, move |bound: &mut Bound<M, V>, input, event, cx| {
                        if matches!(event, InputEvent::Change) {
                            bound.agreed = V::read(&input.read(cx).unmask_value());
                            let answer = bound.agreed.clone();
                            sheet.update(cx, |sheet, cx| {
                                sheet.change(cx, |editor, _| *at(editor) = answer)
                            });
                        }
                    });
                Bound {
                    input,
                    agreed: answer.clone(),
                    _typing: typing,
                }
            });
        let window = &mut *self.window;
        bound.update(self.cx, |bound, cx| {
            if bound.agreed != answer {
                let text = answer.text();
                bound
                    .input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                bound.agreed = answer;
            }
            bound.input.clone()
        })
    }
}

/// A control with its name above it and a note under it, as far as they are given.
fn named(
    label: impl Into<SharedString>,
    note: impl Into<SharedString>,
    control: impl IntoElement,
) -> Field {
    let (label, note) = (label.into(), note.into());
    let mut field = field().child(control);
    if !label.is_empty() {
        field = field.label(label);
    }
    if !note.is_empty() {
        field = field.description(note);
    }
    field
}

/// Where the answer to the declared setting `key` is.
fn answer_to<E: 'static>(
    at: At<E, Declared>,
    key: String,
) -> impl Fn(&mut E) -> &mut String + 'static {
    move |editor| at(editor).answer(&key)
}

fn masked(window: &mut Window, cx: &mut Context<InputState>) -> InputState {
    InputState::new(window, cx).masked(true)
}

#[cfg(test)]
mod tests {
    use super::{super::testing, *};
    use crate::host::Answer;
    use gpui::{App, TestAppContext};

    /// An editor of every kind of text.
    #[derive(Default)]
    struct Note {
        title: String,
        tags: Vec<String>,
        more: String,
        extra: Declared,
    }

    impl Editor for Note {
        fn title(&self) -> SharedString {
            "メモ".into()
        }

        fn fields(form: &mut Fields<'_, '_, Self>) {
            form.line("題名", "", |note| &mut note.title);
            form.declared(|note| &mut note.extra);
            form.fold("もっと", |form| {
                form.lines("覚え書き", "", 2, |note| &mut note.more);
            });
            form.lines("タグ", "", 3, |note| &mut note.tags);
        }

        fn save(&self, _: &App) -> Answer<()> {
            Box::pin(std::future::ready(Ok(())))
        }
    }

    /// What is typed becomes the answer, and a list is still typed like any text:
    /// the line that was just begun is not taken back for being empty.
    #[gpui::test]
    fn what_is_typed_is_the_answer(cx: &mut TestAppContext) {
        let (sheet, cx) = testing::sheet(cx, Note::default());
        cx.simulate_keystrokes("tab");
        cx.simulate_input(" 買い物 ");
        cx.simulate_keystrokes("tab tab");
        cx.simulate_input("米");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("卵");
        sheet.update(cx, |sheet, cx| {
            sheet.change(cx, |note, _| {
                assert_eq!(note.title, "買い物");
                assert_eq!(note.tags, ["米", "卵"]);
            });
        });
    }

    /// An answer that something else changed is what the field goes on from, and
    /// the settings the host declares later are drawn like the rest.
    #[gpui::test]
    fn a_field_follows_an_answer_that_changed_by_itself(cx: &mut TestAppContext) {
        let (sheet, cx) = testing::sheet(cx, Note::default());
        cx.simulate_keystrokes("tab");
        cx.simulate_input("買い物");
        sheet.update(cx, |sheet, cx| {
            let size = w::SettingField {
                key: "size".into(),
                ..Default::default()
            };
            sheet.change(cx, |note, _| {
                note.title = "旅行".into();
                note.extra.fields = Some(vec![size]);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("end");
        cx.simulate_input("の計画");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("大");
        sheet.update(cx, |sheet, cx| {
            sheet.change(cx, |note, _| {
                assert_eq!(note.title, "旅行の計画");
                assert_eq!(note.extra.answer("size"), "大");
            });
        });
    }

    /// A folded field is not there to be typed into, and folding it again keeps
    /// what was typed.
    #[gpui::test]
    fn a_fold_hides_its_fields_and_not_their_answers(cx: &mut TestAppContext) {
        let (sheet, cx) = testing::sheet(cx, Note::default());
        // A button is pressed once its key is let go.
        let press = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("enter");
            let keystroke = gpui::Keystroke::parse("enter").unwrap();
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
        };
        cx.simulate_keystrokes("tab tab");
        press(cx);
        cx.simulate_keystrokes("tab");
        cx.simulate_input("開いている");
        cx.simulate_keystrokes("shift-tab");
        press(cx);
        cx.simulate_keystrokes("tab");
        cx.simulate_input("畳んだ後");
        sheet.update(cx, |sheet, cx| {
            sheet.change(cx, |note, _| {
                assert_eq!(note.more, "開いている");
                assert_eq!(note.tags, ["畳んだ後"]);
            });
        });
    }

    #[test]
    fn a_name_and_its_value_are_one_line() {
        let read = w::SettingValues::read("PATH=/bin:/usr=x\nAccept: text/html\n\nEMPTY=\n");
        for (name, value) in [
            ("PATH", "/bin:/usr=x"),
            ("Accept", "text/html"),
            ("EMPTY", ""),
        ] {
            assert_eq!(read[name], value);
        }
        assert_eq!(read.text(), "Accept=text/html\nEMPTY=\nPATH=/bin:/usr=x");
    }
}
