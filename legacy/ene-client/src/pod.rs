//! The pod: the small window a person talks to their companions through.
//!
//! It keeps what is only its own, such as what is typed and which companion it
//! shows. Everything else it reads from the [`Desk`] each time it is drawn.

mod approval;
mod attachments;
#[cfg(windows)]
mod bubble;
mod composer;
mod history;
mod menu;
mod setup;
mod status;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use crate::{
    desktop::{Action, Desk},
    floating,
    host::{Conversation, Earlier, Host, Told},
    network::Clients,
    overlay::Cue,
    plugins::Awaited,
    preferences::Preferences,
    settings,
    sound::Hold,
    state::follow,
};
use anyhow::Result;
use attachments::Attachment;
use ene_rpc as w;
use gpui::{
    AnyElement, AnyWindowHandle, App, AsyncApp, Context, Entity, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, SharedString, Styled as _, Subscription,
    Task, Window,
    base::StyledExt as _,
    component::{ActiveTheme as _, Sizable as _, alert::Alert, input::InputState, menu::PopupMenu},
    div, point,
    prelude::FluentBuilder as _,
    px, size,
};
use status::Status;
use tokio::sync::mpsc;

gpui::actions!(ene, [OpenSettings, ToggleAutoMic, Dismiss]);

/// Where the keys of the pod work.
const KEYS: &str = "Pod";
/// As large as the pod ever is. It is there only where it draws something.
const SIZE: gpui::Size<gpui::Pixels> = size(px(444.), px(620.));

/// Opens the pod and does what the tray and the avatars ask, until it closes.
pub(crate) async fn run(
    awaiting: Awaited,
    mut actions: mpsc::UnboundedReceiver<Action>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (window, pod) = cx.update(|cx| open(awaiting, cx)).await?;
    #[cfg(windows)]
    cx.update(|cx| bubble::open(&pod, cx)).await?;
    while let Some(action) = actions.recv().await {
        let acted = window.update(cx, |_, window, cx| {
            pod.update(cx, |pod, cx| pod.act(action, window, cx));
        });
        if acted.is_err() {
            break;
        }
    }
    Ok(())
}

fn open(awaiting: Awaited, cx: &mut App) -> Task<Result<(AnyWindowHandle, Entity<Pod>)>> {
    cx.bind_keys([
        KeyBinding::new("ctrl-,", OpenSettings, Some(KEYS)),
        KeyBinding::new("ctrl-m", ToggleAutoMic, Some(KEYS)),
        KeyBinding::new("escape", Dismiss, Some(KEYS)),
    ]);
    let screen = cx.primary_display().map(|display| display.visible_bounds());
    let corner = screen.map_or_else(gpui::Point::default, |screen| screen.bottom_right());
    let bounds = gpui::Bounds::from_anchor_and_size(
        gpui::Anchor::BottomRight,
        corner - point(px(14.), px(14.)),
        SIZE,
    );
    floating::open("ene-companion-pod", bounds, true, cx, |window, cx| {
        window.on_window_should_close(cx, |_, cx| {
            cx.quit();
            false
        });
        Pod::new(awaiting, window, cx)
    })
}

struct Pod {
    host: Entity<Host>,
    /// The companion this pod shows.
    companion: String,
    /// What the person was told last, until they dismiss it.
    notice: Option<SharedString>,
    input: Entity<InputState>,
    /// The files that go with the next message.
    attachments: Vec<Attachment>,
    draft: Option<Draft>,
    /// Whether the whole conversation is shown.
    history: bool,
    /// Put away until it is asked for or picked: it draws nothing.
    hidden: bool,
    /// The menu, while it is open.
    menu: Option<(Entity<PopupMenu>, Subscription)>,
    /// The flag a plugin's `ene.desktop.awaitingUser()` guard reads.
    awaiting: Awaited,
}

/// A message the host has not taken yet. No other is sent before it is taken or
/// given up, so it is never lost.
struct Draft {
    request: w::SendRequest,
    sending: bool,
}

/// What a companion is saying.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Speech {
    /// Nothing yet: it thinks about what to say.
    Thinking,
    Said(String),
}

impl Speech {
    /// What a reply says as far as it is written.
    fn of(reply: &str) -> Self {
        if reply.is_empty() {
            Self::Thinking
        } else {
            Self::Said(reply.to_owned())
        }
    }
}

impl Pod {
    fn new(awaiting: Awaited, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let desk = Desk::of(cx);
        let host = desk.host.clone();
        follow(desk.preferences.watch(), cx);
        follow(desk.ears.status(), cx);
        follow(desk.speaker.heard(), cx);
        follow(desk.overlay.shown(), cx);
        cx.observe(&host, |pod, _, cx| pod.catch_up(cx)).detach();
        cx.subscribe_in(&host, window, Self::told).detach();
        cx.observe_global::<Desk>(|_, cx| cx.notify()).detach();
        cx.observe_self(|pod, cx| pod.report(cx)).detach();
        cx.observe_window_activation(window, |pod, window, cx| {
            if window.is_window_active() {
                pod.hidden = false;
            } else {
                pod.menu = None;
            }
            cx.notify();
        })
        .detach();
        Self {
            host,
            companion: String::new(),
            notice: None,
            input: composer::input(window, cx),
            attachments: Vec::new(),
            draft: None,
            history: false,
            hidden: false,
            menu: None,
            awaiting,
        }
    }

    /// Keeps to a companion that exists and reads its latest messages.
    fn catch_up(&mut self, cx: &mut Context<Self>) {
        let host = self.host.read(cx);
        if host.companion(&self.companion).is_none() {
            let first = host.here().next();
            let first = first.or_else(|| host.snapshot.companions.first());
            self.companion = first.map_or_else(String::new, |companion| companion.id.clone());
        }
        let unread = self.conversation(cx).earlier == Earlier::Unread;
        if unread && host.connected() && !self.companion.is_empty() {
            self.read_earlier(cx);
        }
        cx.notify();
    }

    fn read_earlier(&self, cx: &mut Context<Self>) {
        let companion = &self.companion;
        self.host
            .update(cx, |host, cx| host.read_earlier(companion, cx));
    }

    fn told(&mut self, _: &Entity<Host>, told: &Told, window: &mut Window, cx: &mut Context<Self>) {
        match told {
            Told::Notice { companion, text } => {
                if companion.as_ref().is_none_or(|id| *id == self.companion) {
                    self.say(text.clone(), cx);
                }
            }
            Told::Retracted { companion, text } => {
                if *companion == self.companion {
                    self.give_back(text.clone(), window, cx);
                }
            }
        }
    }

    /// Tells the rest of the desktop what this pod shows.
    fn report(&self, cx: &App) {
        let desk = Desk::of(cx);
        // A plugin changes nothing while the person has something to decide, so
        // no model can answer its own approval.
        let approvals = &self.host.read(cx).snapshot.approvals;
        let deciding = !approvals.is_empty() || self.unready(cx).is_some();
        self.awaiting.set(deciding || desk.settings.is_some());
        let role = Status::of(self, cx).role();
        desk.overlay.busy(&self.companion, role);
    }

    /// Has the host do something, and says so here when it did not.
    fn tell<F>(&self, cx: &Context<Self>, order: impl FnOnce(Clients) -> F)
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let done = self.host.read(cx).ask(order);
        cx.spawn(async move |pod, cx| {
            if let Err(reason) = done.await {
                let _closed = pod.update(cx, |pod, cx| pod.say(reason, cx));
            }
        })
        .detach();
    }

    /// Changes this device's preferences, and says so when they cannot be kept.
    fn prefer(&mut self, change: impl FnOnce(&mut Preferences), cx: &mut Context<Self>) {
        if Desk::of(cx).preferences.change(change).is_err() {
            self.say("設定を保存できませんでした。", cx);
        }
    }

    /// Shows `text` above the composer until it is dismissed.
    fn say(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.notice = Some(text.into());
        cx.notify();
    }

    /// Does what the menu, the tray or an avatar asked of this desktop.
    fn act(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Action::Chat => self.show(window, cx),
            Action::Select(companion) => {
                self.select(companion, cx);
                self.show(window, cx);
            }
            Action::Menu(companion) => {
                self.select(companion, cx);
                self.show(window, cx);
                self.open_menu(window, cx);
            }
            Action::Attach { character, paths } => {
                self.select(character, cx);
                self.show(window, cx);
                self.attach(paths, cx);
            }
            Action::Moved { character, place } => {
                self.prefer(
                    |now| now.avatars.entry(character).or_default().place = place,
                    cx,
                );
            }
            Action::Resize(size) => {
                let companion = self.companion.clone();
                self.prefer(
                    |now| now.avatars.entry(companion).or_default().size = size,
                    cx,
                );
            }
            Action::Center => {
                let _unread = Desk::of(cx).overlay.cue(&self.companion, Cue::Center);
            }
            Action::AvatarUnavailable(character) => {
                if self.companion == character {
                    self.say("アバターのモデルを読み込めませんでした。", cx);
                }
            }
            Action::OverlayUnavailable => self.say(
                "アバターを表示できません。ene を起動し直すと直ることがあります（Linux の X11 では表示できません）。",
                cx,
            ),
            Action::ToggleHistory => self.history = !self.history,
            Action::ToggleAutoMic => {
                let ears = &Desk::of(cx).ears;
                ears.set_mode(ears.mode().toggled());
            }
            Action::ToggleMicMute => {
                let ears = &Desk::of(cx).ears;
                ears.set_mode(ears.mode().mute_toggled());
            }
            Action::ToggleSpeaker => self.prefer(|now| now.speaker = !now.speaker, cx),
            Action::Settings => settings::open(settings::Page::Companions, cx),
            Action::Hide => {
                self.hidden = true;
                // With the frame that draws nothing, the last one to be drawn. A
                // desktop that cannot minimize a window is left with an empty one.
                window.on_next_frame(|window, _| window.minimize_window());
            }
            Action::Quit => cx.quit(),
        }
        cx.notify();
    }

    /// Brings the pod to the front, ready to be typed into.
    fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hidden = false;
        cx.activate(true);
        window.activate_window();
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn select(&mut self, companion: String, cx: &mut Context<Self>) {
        self.companion = companion;
        self.catch_up(cx);
    }

    fn conversation<'a>(&self, cx: &'a App) -> &'a Conversation {
        self.host.read(cx).conversations.of(&self.companion)
    }

    /// The companion shown here, while it has no model to talk with.
    fn unready<'a>(&self, cx: &'a App) -> Option<&'a w::Companion> {
        let host = self.host.read(cx);
        let companion = host.companion(&self.companion)?;
        let role = w::model_selection::Role::Dialogue;
        host.serving(companion, role).is_none().then_some(companion)
    }

    /// What the companion is saying now. A voice is followed sentence by
    /// sentence, so the text does not race ahead of it.
    fn speech(&self, cx: &App) -> Option<Speech> {
        let heard = Desk::of(cx).speaker.heard();
        let heard = heard.borrow();
        if heard.companion == self.companion && !heard.caption.is_empty() {
            return Some(Speech::Said(heard.caption.clone()));
        }
        self.conversation(cx).reply().map(Speech::of)
    }

    /// Whether the avatar has a bubble of its own to speak in.
    fn speaks_beside_avatar(&self, cx: &App) -> bool {
        let characters = Desk::of(cx).overlay.characters();
        cfg!(windows) && characters.contains(&self.companion)
    }

    /// What takes the room above the composer, the most urgent first.
    fn panel(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let host = self.host.read(cx);
        if !host.connected() {
            Some(setup::unreachable(host.ever_connected, cx))
        } else if !host.snapshot.approvals.is_empty() {
            Some(self.approval(window, cx))
        } else if self.unready(cx).is_some() {
            Some(setup::speechless(cx))
        } else if self.history {
            Some(self.whole_conversation(cx))
        } else if self.speaks_beside_avatar(cx) {
            None
        } else {
            self.latest_words(cx)
        }
    }

    /// The name and the state of the companion, and the handle of the window.
    fn nameplate(&self, cx: &App) -> impl IntoElement {
        let status = Status::of(self, cx);
        let companion = self.host.read(cx).companion(&self.companion);
        let name = companion.map_or("ene", |companion| &companion.name);
        let plate = div()
            .flex_none()
            .h_flex()
            .gap_1p5()
            .px_3()
            .py_1()
            .rounded_full()
            .border_2()
            .border_color(cx.theme().background)
            .bg(cx.theme().primary)
            .text_color(cx.theme().primary_foreground)
            .text_xs()
            .font_bold()
            .child(div().size_1p5().rounded_full().bg(status.color(cx)))
            .child(format!("{name} ・ {}", status.word()));
        floating::drags(plate)
    }
}

impl Render for Pod {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.hidden {
            let nothing = div().relative().size_0().child(floating::here());
            return nothing.into_any_element();
        }
        let panel = self.panel(window, cx).map(|panel| {
            div()
                .w_full()
                .min_h_0()
                .v_flex()
                .p_4()
                .rounded_3xl()
                .border_2()
                .border_color(cx.theme().border)
                .bg(cx.theme().background)
                .shadow_md()
                .child(panel)
        });
        let notice = self.notice.clone().map(|text| {
            Alert::warning("notice", text)
                .small()
                .flex_none()
                .bg(cx.theme().background)
                .on_close(cx.listener(|pod, _, _, cx| {
                    pod.notice = None;
                    cx.notify();
                }))
        });
        let plate = div()
            .flex_none()
            .h_flex()
            .justify_between()
            .gap_2()
            .child(self.nameplate(cx))
            .children(self.hearing(cx));
        let menu_open = self.menu.is_some();
        div()
            .id("pod")
            .key_context(KEYS)
            .on_action(cx.listener(|pod, _: &OpenSettings, window, cx| {
                pod.act(Action::Settings, window, cx);
            }))
            .on_action(cx.listener(|pod, _: &ToggleAutoMic, window, cx| {
                pod.act(Action::ToggleAutoMic, window, cx);
            }))
            .on_action(cx.listener(|pod, _: &Dismiss, _, cx| {
                let ears = &Desk::of(cx).ears;
                if ears.holds(Hold::Talk) {
                    ears.cancel(Hold::Talk);
                } else {
                    pod.notice = None;
                    cx.notify();
                }
            }))
            // A desktop may give the window more room than was asked for.
            .absolute()
            .right_0()
            .bottom_0()
            .size_full()
            .max_w(SIZE.width)
            .max_h(SIZE.height)
            .p(px(14.))
            .v_flex()
            .justify_end()
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .relative()
                    .w_full()
                    .max_h_full()
                    .v_flex()
                    .gap_2()
                    .children(panel)
                    .children(notice)
                    .children(self.unsent(cx))
                    .children(self.greeting(cx))
                    .children(self.attached(cx))
                    .child(plate)
                    .child(self.composer(cx))
                    .when(!menu_open, |column| column.child(floating::here())),
            )
            // The menu is drawn anywhere above the composer.
            .when(menu_open, |pod| pod.child(floating::here()))
            .into_any_element()
    }
}
