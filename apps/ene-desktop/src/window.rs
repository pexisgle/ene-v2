mod approvals;
mod controls;
mod events;
mod preferences;
mod render;

use crate::{
    Local,
    network::{Action, Update, mutation},
    renderer::Renderer,
    settings::Settings,
    sound::{Capture, Playback, Segment},
    ui::{
        icons::{Icon, icon},
        theme::{Theme, companion_palette, resolve_ui_font_family},
    },
};
use ene_rpc::{self as w, event::Payload};
use gpui::component::{
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, InteractiveElement as _,
    IntoElement, KeyBinding, MouseButton, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window as GpuiWindow, div, px,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::atomic::Ordering,
    time::Duration,
};
use tokio::sync::mpsc;

gpui::actions!(ene, [OpenSettings, ToggleAutoMic, StopOrCancel]);

pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("ctrl-m", ToggleAutoMic, None),
        KeyBinding::new("cmd-m", ToggleAutoMic, None),
        KeyBinding::new("escape", StopOrCancel, None),
    ]);
}

pub(crate) struct Window {
    actions: mpsc::Sender<Action>,
    snapshot: w::Snapshot,
    cursor: Option<w::Cursor>,
    companion: String,
    history: HashMap<String, Timeline>,
    working: Option<String>,
    partial: String,
    connected: bool,
    notice: String,
    input: Entity<InputState>,
    _input_subscription: Subscription,
    draft: Option<Draft>,
    expanded_approvals: HashSet<String>,
    settings: Settings,
    onboarding: crate::onboarding::Onboarding,
    settings_window: Option<gpui::AnyWindowHandle>,
    compact: bool,
    managed_host: bool,
    config: PathBuf,
    local: Local,
    renderer: Option<Renderer>,
    playback: Playback,
    capture: Option<Capture>,
    capture_generation: Option<u64>,
}

pub(crate) struct WindowInit {
    pub actions: mpsc::Sender<Action>,
    pub updates: mpsc::Receiver<Update>,
    pub renderer: Option<Renderer>,
    pub config: PathBuf,
    pub local: Local,
    pub managed_host: bool,
}

#[derive(Default)]
struct Timeline {
    messages: BTreeMap<u64, w::Message>,
    next_before: Option<u64>,
}

struct Draft {
    request: w::SendRequest,
    sending: bool,
}

impl Window {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Self>, init: WindowInit) -> Self {
        let WindowInit {
            actions,
            mut updates,
            renderer,
            config,
            local,
            managed_host,
        } = init;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("メッセージを入力"));
        let input_subscription = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if matches!(
                    event,
                    InputEvent::PressEnter {
                        secondary: false,
                        shift: false
                    }
                ) {
                    let composing = input.update(cx, |state, cx| {
                        state.marked_text_range(window, cx).is_some()
                    });
                    if !composing {
                        this.send_text(cx);
                    }
                }
            },
        );
        let settings = Settings::new(window, cx);
        let onboarding = crate::onboarding::Onboarding::new(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(update) = updates.recv().await {
                if this
                    .update_in(cx, |this, window, cx| this.apply(update, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let timer = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                timer.timer(Duration::from_millis(16)).await;
                if this.update(cx, |window, cx| window.poll_sound(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            actions,
            snapshot: w::Snapshot::default(),
            cursor: None,
            companion: String::new(),
            history: HashMap::new(),
            working: None,
            partial: String::new(),
            connected: false,
            notice: String::new(),
            input,
            _input_subscription: input_subscription,
            draft: None,
            expanded_approvals: HashSet::new(),
            settings,
            onboarding,
            settings_window: None,
            compact: false,
            managed_host,
            config,
            local,
            renderer,
            playback: Playback::new(),
            capture: None,
            capture_generation: None,
        }
    }

    pub(crate) fn tray_action(
        &mut self,
        action: crate::tray::Action,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        use crate::tray::Action;
        match action {
            Action::Settings => self.open_settings(cx),
            Action::Chat | Action::Select(_) => {
                if let Action::Select(ref companion) = action
                    && self
                        .snapshot
                        .companions
                        .iter()
                        .any(|item| item.id == *companion)
                {
                    self.companion.clone_from(companion);
                    self.submit(crate::network::Action::History(companion.clone(), 0));
                }
                cx.activate(true);
                window.activate_window();
            }
            Action::Hide => window.minimize_window(),
            Action::ToggleAutoMic => self.toggle_auto_mic(cx),
            Action::Mute => self.toggle_speaker(),
            Action::Center => self.center_avatar(cx),
            Action::Quit => cx.quit(),
        }
        cx.notify();
    }

    pub(crate) fn center_avatar(&self, cx: &mut Context<Self>) {
        if let Some(renderer) = self.renderer.clone() {
            let character = self.companion.clone();
            cx.spawn(async move |_, _| {
                let _result = renderer
                    .command(ene_core::avatar::Command::Center {
                        character,
                        monitor: None,
                    })
                    .await;
            })
            .detach();
        }
    }

    pub(crate) fn toggle_auto_mic(&mut self, cx: &mut Context<Self>) {
        let was_auto = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.automatic.load(Ordering::Relaxed));
        if was_auto {
            if let Some(capture) = &self.capture {
                capture.automatic.store(false, Ordering::Relaxed);
            }
            self.capture.take();
        } else if let Some(capture) = self.microphone() {
            capture.automatic.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    pub(crate) fn cancel_ptt(&mut self, cx: &mut Context<Self>) {
        if let Some(capture) = &self.capture {
            capture.cancel();
        }
        self.capture_generation = None;
        cx.notify();
    }

    fn stop_or_cancel(&mut self, cx: &mut Context<Self>) {
        let holding = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.held.load(Ordering::Relaxed));
        if holding {
            self.cancel_ptt(cx);
            return;
        }
        if !self.notice.is_empty() {
            self.notice.clear();
            cx.notify();
            return;
        }
        if self.working.is_some() || !self.playback.utterance.is_empty() {
            self.playback.clear();
            if !self.companion.is_empty() {
                self.submit(Action::Stop(w::StopRequest {
                    mutation: mutation(0),
                    id: self.companion.clone(),
                    ..Default::default()
                }));
            }
            cx.notify();
        }
    }

    fn toggle_speaker(&mut self) {
        self.local.speaker = !self.local.speaker;
        if !self.local.speaker {
            self.playback.clear();
        }
        self.submit(Action::Speaker(self.local.speaker));
        self.persist();
    }

    fn apply(&mut self, update: Update, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        events::apply_update(self, update, window, cx);
    }

    fn send_text(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_owned();
        if text.is_empty()
            || self.companion.is_empty()
            || !self.connected
            || self.draft.as_ref().is_some_and(|draft| draft.sending)
        {
            return;
        }
        let request = self
            .draft
            .as_ref()
            .filter(|draft| {
                draft.request.text == text && draft.request.companion_id == self.companion
            })
            .map_or_else(
                || w::SendRequest {
                    mutation: mutation(0),
                    companion_id: self.companion.clone(),
                    text: text.clone(),
                    ..Default::default()
                },
                |draft| draft.request.clone(),
            );
        if self.submit(Action::Send(request.clone())) {
            self.draft = Some(Draft {
                request,
                sending: true,
            });
            self.notice.clear();
        }
        cx.notify();
    }

    fn retry_draft(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self
            .draft
            .as_ref()
            .filter(|draft| !draft.sending)
            .map(|draft| draft.request.clone())
        else {
            return;
        };
        if !self.connected {
            return;
        }
        if self.submit(Action::Send(request)) {
            if let Some(draft) = &mut self.draft {
                draft.sending = true;
            }
            self.notice.clear();
        }
        cx.notify();
    }

    fn dismiss_draft(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        cx.notify();
    }

    fn submit(&mut self, action: Action) -> bool {
        if self.actions.try_send(action).is_err() {
            self.notice = "処理中です。もう一度お試しください。".into();
            return false;
        }
        true
    }

    fn poll_sound(&mut self, cx: &mut Context<Self>) {
        if let Some(renderer) = &self.renderer {
            renderer.lip(self.playback.companion.clone(), self.playback.rms());
        }
        if let Some(capture) = &self.capture {
            let level = capture.level();
            if self.settings.voice.recording && self.settings.voice.level != level {
                self.settings.voice.level = level;
                cx.notify();
            }
            for segment in capture.take() {
                match segment {
                    Segment::Start { diagnostic } => {
                        self.capture_generation = self
                            .snapshot
                            .activations
                            .iter()
                            .find(|active| {
                                active.companion_id == self.companion
                                    && active.device_id == self.local.id
                            })
                            .map(|active| active.generation);
                        if !diagnostic && let Some(generation) = self.capture_generation {
                            self.playback.clear();
                            self.submit(Action::Interrupt(generation));
                        }
                    }
                    Segment::Audio {
                        pcm,
                        rate,
                        diagnostic,
                    } => {
                        if let Some(generation) = self.capture_generation.take() {
                            self.submit(Action::Capture(generation, pcm, rate, diagnostic));
                        }
                    }
                }
            }
        }
    }

    fn persist(&self) {
        if self.local.save(&self.config).is_err() {
            tracing::warn!("desktop settings could not be saved");
        }
    }

    fn microphone(&mut self) -> Option<&Capture> {
        if self.capture.is_none() {
            match Capture::open(self.playback.amplitude()) {
                Ok(capture) => self.capture = Some(capture),
                Err(_) => self.notice = "マイクを開けません。".into(),
            }
        }
        self.capture.as_ref()
    }

    fn holding(&mut self, value: bool, cx: &mut Context<Self>) {
        if value && !self.connected {
            return;
        }
        if value {
            self.microphone();
        }
        if let Some(capture) = &self.capture {
            capture.held.store(value, Ordering::Relaxed);
        }
        cx.notify();
    }
}

pub(crate) fn value(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}
