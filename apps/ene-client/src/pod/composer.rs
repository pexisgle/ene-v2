//! Where the person writes or speaks: the field, what it says about itself, and
//! the message that leaves it.

use super::{Draft, Pod, attachments};
use crate::{
    desktop::{Action, Desk},
    sound::{Hold, Mode},
    ui::icons::Icon,
};
use ene_rpc as w;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EntityInputHandler as _,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Styled as _, Window,
    base::StyledExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
};

/// What an empty conversation offers to begin with.
const GREETING: &str = "こんにちは";

/// The field, which sends what it holds on Enter.
pub(super) fn input(window: &mut Window, cx: &mut Context<Pod>) -> Entity<InputState> {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("メッセージを入力…"));
    cx.observe(&input, |_, _, cx| cx.notify()).detach();
    cx.subscribe_in(&input, window, |pod, _, event, window, cx| {
        let entered = matches!(
            event,
            InputEvent::PressEnter {
                secondary: false,
                shift: false
            }
        );
        if entered && !pod.composing(window, cx) {
            pod.send_typed(window, cx);
        }
    })
    .detach();
    input
}

impl Pod {
    /// The field with its buttons.
    pub(super) fn composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let written = !self.typed(cx).is_empty() || !self.attachments.is_empty();
        let send = Button::new("send")
            .primary()
            .rounded_full()
            .icon(Icon::Send)
            .accessibility_label("メッセージを送信")
            .disabled(!written || !self.can_send(cx))
            .on_click(cx.listener(|pod, _, window, cx| pod.send_typed(window, cx)));
        let buttons = div()
            .h_flex()
            .gap_1()
            .child(self.microphone(cx))
            .child(send)
            .child(self.menu_button(cx));
        Input::new(&self.input)
            .large()
            .flex_none()
            .rounded_full()
            .border_2()
            .bg(cx.theme().background)
            .shadow_md()
            .suffix(buttons)
    }

    /// Held down to talk, or pressed to mute it while it always listens.
    fn microphone(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ears = &Desk::of(cx).ears;
        let (mode, held) = (ears.mode(), ears.holds(Hold::Talk));
        let (icon, hint) = match mode {
            Mode::PushToTalk => (Icon::Mic, "押している間だけ話す（Ctrl+M で常に聞き取る）"),
            Mode::Automatic => (Icon::Mic, "マイクをミュート"),
            Mode::Muted => (Icon::MicOff, "ミュートを解除"),
        };
        let button = Button::new("microphone")
            .rounded_full()
            .icon(icon)
            .tooltip(hint)
            .accessibility_label(hint)
            .map(|button| match mode {
                _ if held => button.primary(),
                Mode::Automatic => button.success(),
                Mode::PushToTalk | Mode::Muted => button.ghost(),
            });
        if mode.automatic() {
            let mute = cx.listener(|pod, _, window, cx| {
                pod.act(Action::ToggleMicMute, window, cx);
            });
            return button.on_click(mute).into_any_element();
        }
        div()
            .child(button)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|pod, _, _, cx| {
                    if pod.host.read(cx).connected() {
                        Desk::of(cx).ears.press(Hold::Talk);
                    }
                }),
            )
            .on_mouse_up(MouseButton::Left, |_, _, cx| {
                Desk::of(cx).ears.release(Hold::Talk);
            })
            .on_mouse_up_out(MouseButton::Left, |_, _, cx| {
                Desk::of(cx).ears.release(Hold::Talk);
            })
            .into_any_element()
    }

    /// The words the microphone hears, while it hears any.
    pub(super) fn hearing(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ears = &Desk::of(cx).ears;
        let held = ears.holds(Hold::Talk);
        let words = match ears.now().interim.as_str() {
            "" if held => "聞き取っています…".to_owned(),
            "" => return None,
            words => format!("「{words}」"),
        };
        let cancel = Button::new("cancel-talking")
            .ghost()
            .xsmall()
            .icon(Icon::Close)
            .accessibility_label("音声入力を取り消す")
            .on_click(|_, _, cx| Desk::of(cx).ears.cancel(Hold::Talk));
        let heard = Tag::success()
            .rounded_full()
            .min_w_0()
            .child(div().min_w_0().truncate().child(words))
            .when(held, |tag| tag.child(cancel));
        Some(heard.into_any_element())
    }

    pub(super) fn typed(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    /// Whether an input method is still converting what is typed.
    fn composing(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.input.update(cx, |input, cx| {
            input.marked_text_range(window, cx).is_some()
        })
    }

    /// Puts the words of a message that was taken back into the field, unless
    /// something was typed since, which belongs to the next message.
    pub(super) fn give_back(&self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.typed(cx).is_empty() && !self.composing(window, cx) {
            self.input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    fn can_send(&self, cx: &App) -> bool {
        let host = self.host.read(cx);
        host.connected()
            && host.companion(&self.companion).is_some()
            && self.unready(cx).is_none()
            && self.draft.is_none()
    }

    fn send_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.typed(cx);
        if self.can_send(cx) && !(typed.is_empty() && self.attachments.is_empty()) {
            let files = std::mem::take(&mut self.attachments);
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.send(attachments::enclose(typed, &files), cx);
        }
    }

    fn send(&mut self, text: String, cx: &mut Context<Self>) {
        // The host stops the running reply, and its voice stops here.
        Desk::of(cx).speaker.interrupt();
        let request = w::SendRequest {
            companion_id: self.companion.clone(),
            text,
            message_id: crate::network::id(),
            ..Default::default()
        };
        self.deliver(request, cx);
    }

    /// Has the host take a message. One it may have taken already is taken once.
    fn deliver(&mut self, request: w::SendRequest, cx: &mut Context<Self>) {
        self.notice = None;
        self.draft = Some(Draft {
            request: request.clone(),
            sending: true,
        });
        let taken = self.host.read(cx).ask(async move |clients| {
            clients.chat.send(request).await?;
            Ok(())
        });
        cx.spawn(async move |pod, cx| {
            let taken = taken.await;
            let _closed = pod.update(cx, |pod, cx| {
                if let Err(reason) = taken {
                    if let Some(draft) = &mut pod.draft {
                        draft.sending = false;
                    }
                    pod.say(reason, cx);
                } else {
                    pod.draft = None;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The message that did not reach the host, to be sent again or given up.
    pub(super) fn unsent(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let draft = self.draft.as_ref().filter(|draft| !draft.sending)?;
        let request = draft.request.clone();
        let again = Button::new("send-again")
            .danger()
            .small()
            .icon(Icon::RefreshCw)
            .label("再送信")
            .on_click(cx.listener(move |pod, _, _, cx| pod.deliver(request.clone(), cx)));
        let forget = Button::new("forget")
            .ghost()
            .small()
            .label("破棄")
            .on_click(cx.listener(|pod, _, _, cx| {
                pod.draft = None;
                cx.notify();
            }));
        Some(
            div()
                .flex_none()
                .h_flex()
                .gap_1()
                .py_1()
                .pl_3()
                .pr_1()
                .rounded_xl()
                .border_1()
                .border_color(cx.theme().danger)
                .bg(cx.theme().background)
                .text_color(cx.theme().danger)
                .text_sm()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("未送信: {}", draft.request.text)),
                )
                .child(again)
                .child(forget),
        )
    }

    /// Something to begin an empty conversation with.
    pub(super) fn greeting(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let conversation = self.conversation(cx);
        let begun = conversation.messages().next().is_some() || conversation.reply().is_some();
        (!begun && self.can_send(cx)).then(|| {
            Button::new("greet")
                .primary()
                .flex_none()
                .icon(Icon::Send)
                .label(format!("「{GREETING}」を送る"))
                .on_click(cx.listener(|pod, _, _, cx| pod.send(GREETING.to_owned(), cx)))
        })
    }
}
