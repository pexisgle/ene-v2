//! The pod window: its state, its key bindings and the settings studio it owns.
//!
//! The studio talks to the host through [`Action`]s, but the actions that only
//! touch this process (pod visibility, voice history, remote target) are
//! implemented here so a switch can act without a round trip.

mod approvals;
mod bubble;
mod chat;
mod click_through;
mod composer;
mod confirmation;
pub(crate) use confirmation::Confirmation;
mod conversations;
mod events;
pub(crate) mod layout;
mod menu;
mod pod;
mod voice;

use crate::{
    Local,
    network::{Action, Update},
    overlay::renderer::Renderer,
    plugins::Awaited,
    settings::{Chapter, Settings, SetupStep},
    sound::{
        Capture, PlaybackHandle, VadPause, VadPreset, VadSensitivity, VoiceDiagnostics, VoiceEvent,
        VoiceModelWiring,
    },
    ui::{
        icons::{Icon, icon},
        theme::{Theme, companion_palette, resolve_ui_font_family},
        widgets::Tone,
    },
};
use ene_rpc::{self as w, event::Payload};
use gpui::base::StyledExt;
use gpui::component::input::{InputEvent, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window as GpuiWindow, div, px,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::atomic::Ordering,
};
use tokio::sync::mpsc;

gpui::actions!(ene, [OpenSettings, ToggleAutoMic, StopOrCancel]);

/// The key context the pod root declares with `.key_context(..)`.
pub(super) const POD_KEY_CONTEXT: &str = "CompanionPod";

pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-,", OpenSettings, Some(POD_KEY_CONTEXT)),
        KeyBinding::new("cmd-,", OpenSettings, Some(POD_KEY_CONTEXT)),
        KeyBinding::new("ctrl-m", ToggleAutoMic, Some(POD_KEY_CONTEXT)),
        KeyBinding::new("cmd-m", ToggleAutoMic, Some(POD_KEY_CONTEXT)),
        KeyBinding::new("escape", StopOrCancel, Some(POD_KEY_CONTEXT)),
    ]);
}

pub(crate) struct Window {
    access: tokio::sync::watch::Sender<crate::network::DeviceAccess>,
    watch_available: bool,
    actions: mpsc::Sender<Action>,
    snapshot: w::Snapshot,
    companion: String,
    conversations: conversations::Conversations,
    connected: bool,
    ever_connected: bool,
    notice: String,
    input: Entity<InputState>,
    _input_subscription: Subscription,
    /// The composer input itself, so the send orb follows every edit.
    _input_observation: Subscription,
    draft: Option<Draft>,
    attachments: HashMap<String, Vec<chat::Attachment>>,
    expanded_approvals: HashSet<String>,
    /// The boxes the last frame painted, so clicks on everything else reach the
    /// application below instead of this window.
    painted: click_through::Painted,
    settings: Settings,
    pub(crate) onboarding: crate::onboarding::Onboarding,
    settings_window: Option<gpui::AnyWindowHandle>,
    /// Whether a settings window is being opened, so one click opens one window.
    settings_opening: bool,
    /// The pod window itself, so the studio can hide and re-show it.
    pod_window: Option<gpui::AnyWindowHandle>,
    pod_visible: bool,
    expanded: bool,
    menu_open: bool,
    managed_host: bool,
    /// The newest path prompt; an older answer is dropped instead of applied.
    file_picker: u64,
    config: PathBuf,
    local: Local,
    renderer: Option<Renderer>,
    playback: PlaybackHandle,
    capture: Option<Capture>,
    /// The hot-swap slot the background voice model loader fills.
    models: VoiceModelWiring,
    voice: VoiceDiagnostics,
    events: mpsc::UnboundedSender<VoiceEvent>,
    last_size: gpui::Size<gpui::Pixels>,
    #[cfg(any(windows, target_os = "linux"))]
    resize_anchor: Option<(i32, gpui::Size<gpui::Pixels>)>,
    /// The speech bubble window that follows the avatar's head, if any.
    bubble: Option<Entity<bubble::SpeechBubble>>,
    /// The newest head position of the visible companion's avatar.
    head: Option<[i32; 2]>,
    /// Whether the head bubble's tail sits on its left side.
    tail_left: bool,
    /// The flag a plugin's `ene.desktop.awaitingUser()` guard reads, shared
    /// with every plugin, kept in step with [`Waiting`] by [`Window::sync_awaiting`].
    awaiting: Awaited,
    /// Clears the settings handle when its window goes away, however it was
    /// closed, so the guard flag cannot stay set.
    _settings_closed: Subscription,
}

pub(crate) struct WindowInit {
    pub access: tokio::sync::watch::Sender<crate::network::DeviceAccess>,
    pub actions: mpsc::Sender<Action>,
    pub updates: mpsc::Receiver<Update>,
    pub renderer: Option<Renderer>,
    pub config: PathBuf,
    pub local: Local,
    pub managed_host: bool,
    pub events: mpsc::UnboundedSender<VoiceEvent>,
    pub playback: PlaybackHandle,
    pub models: VoiceModelWiring,
    pub awaiting: Awaited,
}

struct Draft {
    input: String,
    files: Vec<chat::Attachment>,
    request: w::SendRequest,
    sending: bool,
}

/// What ene's own screens are waiting for the person to decide.
///
/// A plugin's `guard` refuses to change anything while any of these is true, so
/// the AI cannot answer its own approval. It is recomputed from the window's
/// state rather than toggled, so it cannot stay stuck either way, and a card
/// counts even when the pod is collapsed or the card is scrolled away: what
/// matters is that a decision is waiting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Waiting {
    /// One or more approval cards the person has not answered, for any
    /// companion on this desktop.
    pub(super) approvals: bool,
    /// The settings window, which asks for providers, plugin switches and the
    /// downloads those bring, and holds the confirmations for removing data.
    pub(super) settings: bool,
    /// The first-run setup in the bubble, which asks who the companion is and
    /// which model it speaks with.
    pub(super) onboarding: bool,
}

impl Waiting {
    /// Whether anything at all waits, which is what a plugin's guard sees.
    pub(super) fn any(self) -> bool {
        self.approvals || self.settings || self.onboarding
    }

    /// Reports this state to the plugins of this desktop.
    pub(super) fn report(self, awaiting: &Awaited) {
        awaiting.set(self.any());
    }
}

/// What the window shows right now, gathered into [`Waiting`].
pub(super) fn waiting(window: &Window) -> Waiting {
    Waiting {
        approvals: layout::approvals_pending(window),
        settings: window.settings_window.is_some(),
        onboarding: layout::onboarding_companion(window).is_some(),
    }
}

impl Window {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Self>, init: WindowInit) -> Self {
        let WindowInit {
            actions,
            access,
            mut updates,
            renderer,
            config,
            local,
            managed_host,
            events,
            playback,
            models,
            awaiting,
        } = init;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("メッセージを入力…"));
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
                        chat::send_text(this, window, cx);
                    }
                }
            },
        );
        let input_observation = cx.observe(&input, |_, _, cx| cx.notify());
        #[cfg(windows)]
        cx.observe_window_visibility(window, |this, visibility, window, cx| {
            this.pod_visible = visibility.is_visible();
            // Windows restores the last normal frame after activate_window returns.
            // Reconcile against that frame before asking for the current mode's size.
            if this.pod_visible {
                this.last_size = window.bounds().size;
            }
            this.resize_anchor = None;
            cx.notify();
        })
        .detach();
        let settings = Settings::new(window, cx);
        let onboarding = crate::onboarding::Onboarding::new(window, cx);
        let settings_closed = Self::watch_settings_close(cx);
        // Nothing waits before the first update arrives.
        Waiting::default().report(&awaiting);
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
        let painted = click_through::Painted::default();
        click_through::track(
            cx,
            window,
            painted.clone(),
            |pod: &Self| pod.pod_visible,
            // A dropdown inside the menu paints layers of its own.
            |pod: &Self| pod.menu_open,
        );
        Self {
            actions,
            access,
            watch_available: false,
            snapshot: w::Snapshot::default(),
            companion: String::new(),
            conversations: conversations::Conversations::default(),
            connected: false,
            ever_connected: false,
            notice: String::new(),
            input,
            _input_subscription: input_subscription,
            _input_observation: input_observation,
            draft: None,
            attachments: HashMap::new(),
            expanded_approvals: HashSet::new(),
            painted,
            settings,
            onboarding,
            settings_window: None,
            settings_opening: false,
            pod_window: Some(window.window_handle()),
            pod_visible: true,
            expanded: false,
            menu_open: false,
            managed_host,
            file_picker: 0,
            config,
            local,
            renderer,
            playback,
            capture: None,
            models,
            voice: VoiceDiagnostics::default(),
            events,
            bubble: None,
            head: None,
            tail_left: false,
            awaiting,
            _settings_closed: settings_closed,
            last_size: gpui::size(px(layout::POD_WIDTH), px(layout::MINI_MIN_HEIGHT)),
            #[cfg(any(windows, target_os = "linux"))]
            resize_anchor: None,
        }
    }

    /// Forgets the settings window the moment it is gone, however it was closed.
    ///
    /// It can go away from its title bar, its own close button or the window
    /// manager, so the handle is dropped when the window disappears rather than
    /// where it was last opened, and the guard flag follows.
    fn watch_settings_close(cx: &mut Context<Self>) -> Subscription {
        let owner = cx.weak_entity();
        cx.on_window_closed(move |cx, id| {
            let _closed = owner.update(cx, |this, _| {
                if this
                    .settings_window
                    .is_some_and(|handle| handle.window_id() == id)
                {
                    this.settings_window = None;
                    this.sync_awaiting();
                }
            });
        })
    }

    pub(crate) fn tray_action(
        &mut self,
        action: &ene_platform_os::tray::Action,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        use ene_platform_os::tray::Action;
        match action {
            Action::Settings => self.open_settings(cx),
            Action::AvatarMenu {
                character,
                monitor,
                position,
            } => {
                if self.companion != *character {
                    self.select_companion(character.clone(), cx);
                }
                self.menu_open = true;
                self.pod_visible = true;
                let desired = layout::desired_size(self);
                layout::apply_size(self, desired, window, cx);
                cx.activate(true);
                window.activate_window();
                raise_pod(window, cx);
                // The dock stays where the user put it; only speech follows the avatar.
                tracing::debug!(%monitor, ?position, "opened avatar menu");
            }
            Action::AvatarHead {
                character,
                position,
            } => {
                if self.companion == *character {
                    bubble::follow(self, *position, cx);
                }
                return;
            }
            Action::AvatarFiles { character, paths } => {
                chat::add_attachment(self, character.clone(), paths.clone(), cx);
                self.show_chat(window, cx);
            }
            Action::AvatarUnavailable(character) => {
                if self.companion == *character {
                    self.notice = "アバターのモデルを読み込めませんでした。".into();
                }
            }
            Action::OverlayUnavailable => {
                self.notice =
                    "アバターを表示できません。表示を再開するには ene を起動し直してください。"
                        .into();
            }
            Action::Chat | Action::Select(_) => {
                if let Action::Select(companion) = action
                    && self
                        .snapshot
                        .companions
                        .iter()
                        .any(|item| item.id == *companion)
                {
                    self.select_companion(companion.clone(), cx);
                }
                self.show_chat(window, cx);
            }
            Action::Hide => self.hide_pod(window),
            Action::ToggleAutoMic => voice::toggle_auto_mic(self, cx),
            Action::Mute => voice::toggle_speaker(self),
            Action::Center => self.center_avatar(),
            Action::Quit => cx.quit(),
        }
        cx.notify();
    }

    fn show_chat(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.pod_visible = true;
        cx.activate(true);
        window.activate_window();
        raise_pod(window, cx);
        if layout::onboarding_companion(self).is_none() {
            self.input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Opens the head-following speech bubble beside `owner`'s pod.
    pub(crate) fn open_speech_bubble(owner: &Entity<Self>, cx: &mut App) {
        bubble::open(owner, cx);
    }

    pub(crate) fn center_avatar(&self) {
        if let Some(renderer) = &self.renderer {
            renderer.center(self.companion.clone());
        }
    }

    fn apply(&mut self, update: Update, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        events::apply_update(self, update, window, cx);
        self.prune_expanded_approvals();
        self.sync_awaiting();
    }

    /// Tells the plugins of this desktop whether one of ene's own screens waits
    /// for the person's answer, so their guards refuse to change anything and
    /// the AI cannot answer itself.
    ///
    /// The flag is derived from what the window shows every time something
    /// changes, so it cannot be left set by a card that went away unannounced.
    fn sync_awaiting(&self) {
        waiting(self).report(&self.awaiting);
    }

    fn submit(&mut self, action: Action) -> bool {
        if self.actions.try_send(action).is_err() {
            self.notice = "処理中です。もう一度お試しください。".into();
            return false;
        }
        true
    }

    fn persist(&self) {
        if self.local.save(&self.config).is_err() {
            tracing::warn!("desktop settings could not be saved");
        }
    }

    fn clear_notice(&mut self) {
        self.notice.clear();
    }

    /// Shows `text` above the composer until something else replaces it.
    pub(crate) fn say(&mut self, text: impl Into<String>) {
        self.notice = text.into();
    }

    /// Forgets the argument panels of approvals the host has already resolved.
    fn prune_expanded_approvals(&mut self) {
        if self.expanded_approvals.is_empty() {
            return;
        }
        let approvals = &self.snapshot.approvals;
        self.expanded_approvals
            .retain(|id| approvals.iter().any(|card| &card.id == id));
    }

    /// Reserves the generation of a new path prompt, invalidating older ones.
    fn next_picker(&mut self) -> u64 {
        self.file_picker = self.file_picker.wrapping_add(1);
        self.file_picker
    }

    /// Switches the visible companion and reloads its page of history.
    pub(super) fn select_companion(&mut self, companion: String, cx: &mut Context<Self>) {
        self.companion.clone_from(&companion);
        self.menu_open = false;
        self.submit(Action::History(companion, 0));
        // Setup is owed by one companion at a time, so the guard flag follows
        // the one being shown.
        self.sync_awaiting();
        cx.notify();
    }

    fn conversation(&self) -> &conversations::Conversation {
        self.conversations.for_companion(&self.companion)
    }
}

impl Window {
    /// Opens the setup step a companion is on once the editor is free and the
    /// services it would offer are known.
    pub(crate) fn sync_setup(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        let step = self.settings.setup_needed();
        if layout::onboarding_companion(self).is_some()
            && self.settings.editor_idle()
            && (step == SetupStep::Model || !self.settings.presets.is_empty())
        {
            self.open_setup(step, window, cx);
        }
    }

    /// Opens a setup step's settings form and lists its models when unknown.
    pub(crate) fn open_setup(
        &mut self,
        step: SetupStep,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        let Some(companion) = layout::onboarding_companion(self).cloned() else {
            return;
        };
        if let Some(id) = self.settings.open_setup(step, &companion, window, cx) {
            self.submit(Action::Models(id, w::model_selection::Role::Dialogue));
        }
        cx.notify();
    }

    pub(crate) fn start_setup(&mut self, action: Action, cx: &mut Context<Self>) {
        let assigning = matches!(action, Action::SetupModel(..));
        if self.submit(action) {
            self.onboarding.started(assigning);
            self.clear_notice();
        }
        cx.notify();
    }

    pub(crate) fn set_device_access(&mut self, eyes: Option<bool>, cx: &mut Context<Self>) {
        self.local.eyes = eyes.unwrap_or(self.local.eyes);
        self.access
            .send_modify(|access| access.set(self.local.eyes));
        self.persist();
        cx.notify();
    }

    pub(crate) fn apply_settings(&mut self, action: Action, cx: &mut Context<Self>) {
        self.submit(action);
        cx.notify();
    }

    pub(crate) fn save_connection_draft(
        &mut self,
        query: w::Connection,
        secret: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key = query.id.clone();
        if self.connected
            && self.settings.pending_connection_write.is_none()
            && self.submit(Action::PutConnection(query, secret))
        {
            self.settings.pending_connection_write = Some(key);
            self.clear_notice();
        }
        cx.notify();
    }

    pub(crate) fn characters(&self) -> &[w::Character] {
        &self.snapshot.characters
    }

    pub(crate) fn editor(&mut self) -> &mut Settings {
        &mut self.settings
    }

    /// Switches the chapter the studio shows, ending a diagnostic recording.
    pub(crate) fn switch_chapter(&mut self, chapter: Chapter) {
        if chapter != Chapter::Device {
            voice::stop_voice_test(self);
        }
        self.settings.set_chapter(chapter);
    }

    pub(crate) fn show_connections(&mut self, page: crate::settings::ConnectionPage) {
        voice::stop_voice_test(self);
        self.settings.show_connections(page);
    }

    /// Shows or hides the floating pod without leaving the studio.
    pub(crate) fn toggle_pod(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.pod_window else {
            return;
        };
        let show = !self.pod_visible;
        let applied = handle.update(cx, |_, window, _| {
            if show {
                window.activate_window();
            } else {
                self.hide_pod(window);
            }
        });
        if applied.is_ok() {
            self.pod_visible = show;
        } else {
            // The pod window is gone, so the switch cannot claim it is shown.
            self.pod_window = None;
            self.pod_visible = false;
        }
        cx.notify();
    }

    fn hide_pod(&mut self, window: &mut GpuiWindow) {
        self.menu_open = false;
        self.pod_visible = false;
        window.minimize_window();
    }

    /// Empties the composer once `sent` has left it.
    ///
    /// The field is cleared when the message is submitted, never when the host
    /// answers: the answer arrives later, and clearing it then would wipe
    /// whatever has been typed in the meantime, an IME composition included.
    fn clear_sent_text(&self, sent: &str, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        if value(&self.input, cx) != sent.trim() {
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    /// Puts a failed send's text back into the composer.
    ///
    /// Only an untouched field is written: anything typed since, including a
    /// composition still being converted, belongs to the next message.
    fn restore_draft(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.as_ref().filter(|draft| !draft.sending) else {
            return;
        };
        let text = draft.input.clone();
        let composing = self.input.update(cx, |input, cx| {
            input.marked_text_range(window, cx).is_some()
        });
        if !chat::restorable(&value(&self.input, cx), composing) {
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }

    /// Puts a failed message's text back into the composer.
    ///
    /// The message left the history because its turn never answered it, so the
    /// words return to the person instead of being retyped — but only into the
    /// empty field of the companion whose pod shows them, and never over what
    /// has been typed since.
    fn restore_retracted(
        &mut self,
        retracted: conversations::Retracted,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        if retracted.companion != self.companion {
            return;
        }
        let composing = self.input.update(cx, |input, cx| {
            input.marked_text_range(window, cx).is_some()
        });
        if !chat::restorable(&value(&self.input, cx), composing) {
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value(retracted.text, window, cx));
    }

    /// Flips the speech output and keeps the persisted flag in step.
    pub(crate) fn toggle_speaker_with(&mut self, cx: &mut Context<Self>) {
        voice::toggle_speaker(self);
        cx.notify();
    }

    pub(crate) fn set_stop_host_on_exit(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let previous = self.local.stop_host_on_exit;
        self.local.stop_host_on_exit = enabled;
        if self.local.save(&self.config).is_err() {
            self.local.stop_host_on_exit = previous;
            self.notice = "終了時のホスト設定を保存できませんでした。".into();
        }
        cx.notify();
    }

    /// Turns always-on voice detection on or off.
    pub(crate) fn set_auto_mic(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if voice::auto_mic(self) != enabled {
            voice::toggle_auto_mic(self, cx);
        }
    }

    /// Changes how eagerly automatic detection opens an utterance.
    pub(crate) fn set_vad_sensitivity(
        &mut self,
        sensitivity: VadSensitivity,
        cx: &mut Context<Self>,
    ) {
        self.set_vad(
            VadPreset {
                sensitivity,
                ..self.local.vad
            },
            cx,
        );
    }

    /// Changes how long a pause keeps an utterance open.
    pub(crate) fn set_vad_pause(&mut self, pause: VadPause, cx: &mut Context<Self>) {
        self.set_vad(
            VadPreset {
                pause,
                ..self.local.vad
            },
            cx,
        );
    }

    /// Turns the echo canceller on or off, so the speaker's reply never opens
    /// the gate as if the user had spoken.
    pub(crate) fn set_vad_aec(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.set_vad(
            VadPreset {
                aec_enabled: enabled,
                ..self.local.vad
            },
            cx,
        );
    }

    /// Persists a detection preset and hands it to the running microphone.
    fn set_vad(&mut self, preset: VadPreset, cx: &mut Context<Self>) {
        let previous = std::mem::replace(&mut self.local.vad, preset);
        if self.local.save(&self.config).is_err() {
            self.local.vad = previous;
            self.notice = "音声検出の設定を保存できませんでした。".into();
            cx.notify();
            return;
        }
        if let Some(capture) = &self.capture {
            capture.signals.set_vad(preset);
        }
        cx.notify();
    }

    /// Asks the companion's speech model for its voices.
    pub(crate) fn request_speakers(&mut self, cx: &mut Context<Self>) {
        let model = self
            .snapshot
            .companions
            .iter()
            .find(|item| item.id == self.companion)
            .and_then(|item| {
                item.models
                    .iter()
                    .find(|model| model.role == w::model_selection::Role::Synthesis)
            })
            .cloned();
        match model {
            Some(model) => {
                self.submit(Action::Voices(model));
            }
            None => self.notice = "読み上げのモデルを先に選んでください。".into(),
        }
        cx.notify();
    }

    pub(crate) fn toggle_voice_test(&mut self, cx: &mut Context<Self>) {
        let recording = !self.settings.voice.recording;
        if voice::microphone(self).is_none() {
            self.settings.voice.recording = false;
            cx.notify();
            return;
        }
        self.settings.voice.recording = recording;
        if let Some(capture) = self.capture.as_ref() {
            if recording {
                // The test drives the gate itself; auto detection comes back after.
                let automatic = capture.signals.automatic.swap(false, Ordering::Relaxed);
                self.settings.voice.start_test(automatic);
            } else if self.settings.voice.stop_test() {
                capture.signals.automatic.store(true, Ordering::Relaxed);
            }
            capture
                .signals
                .diagnostic
                .store(recording, Ordering::Relaxed);
            capture.signals.held.store(recording, Ordering::Relaxed);
            self.voice.muted = capture.signals.muted.load(Ordering::Relaxed);
        }
        cx.notify();
    }

    pub(crate) fn toggle_microphone_mute(&mut self, cx: &mut Context<Self>) {
        let muted = !self.voice.muted;
        let _opened = voice::microphone(self);
        if let Some(capture) = self.capture.as_ref() {
            capture.signals.muted.store(muted, Ordering::Relaxed);
        }
        self.voice.muted = muted;
        cx.notify();
    }

    pub(crate) fn test_speech(&mut self, text: String, cx: &mut Context<Self>) {
        if !text.is_empty() && !self.companion.is_empty() {
            self.submit(Action::Speak(self.companion.clone(), text));
        }
        cx.notify();
    }

    pub(crate) fn choose_workspace(&mut self, cx: &mut Context<Self>) {
        let generation = self.next_picker();
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("作業フォルダーを選ぶ".into()),
        });
        cx.spawn(async move |owner, cx| {
            if let Ok(Ok(Some(mut paths))) = selection.await
                && let Some(path) = paths.pop()
            {
                let _closed = owner.update(cx, |owner, cx| {
                    if owner.file_picker != generation {
                        return;
                    }
                    owner.apply_settings(Action::Workspace(path), cx);
                });
            }
        })
        .detach();
    }

    /// Opens a path prompt for one settings field.
    ///
    /// The answer is applied only while it belongs to the newest prompt, so a
    /// picker that outlives its form cannot write into the next one.
    pub(crate) fn pick_path_for_field(
        &mut self,
        field_index: usize,
        options: gpui::PathPromptOptions,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        let generation = self.next_picker();
        let selection = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |owner, cx| {
            if let Ok(Ok(Some(mut paths))) = selection.await
                && let Some(path) = paths.pop()
            {
                let text = path.to_string_lossy().into_owned();
                let _closed = owner.update_in(cx, |owner, window, cx| {
                    if owner.file_picker != generation {
                        return;
                    }
                    owner
                        .settings
                        .set_field_value(field_index, text, window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Asks before erasing the history of the host this window talks to,
    /// naming that host.
    pub(crate) fn confirm_reset(&self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        let host = if self.managed_host {
            "このパソコンのホスト".to_owned()
        } else {
            self.settings
                .remote_current
                .clone()
                .unwrap_or_else(|| "接続中のホスト".into())
        };
        self.confirm_action(
            Confirmation::new(
                "会話・作業履歴と記憶を消去しますか？",
                "消去する",
                Icon::Trash,
            )
            .detail(format!(
                "{host} の全コンパニオンの会話・作業履歴、記憶、スキルを消去します。実行中の作業は止まります。消去した内容は復元できません。"
            )),
            Action::EraseHistory,
            window,
            cx,
        );
    }

    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.menu_open = false;
        if self.settings_opening {
            return;
        }
        self.submit(Action::Settings);
        self.settings_opening = true;
        cx.spawn(async move |owner, cx| {
            cx.update(|cx| {
                let Some(owner) = owner.upgrade() else { return };
                if let Some(handle) = owner.read(cx).settings_window
                    && handle
                        .update(cx, |_, window, _| window.activate_window())
                        .is_ok()
                {
                    owner.update(cx, |owner, cx| {
                        owner.settings_opening = false;
                        cx.notify();
                    });
                    return;
                }
                let source = owner.clone();
                let bounds = settings_window_bounds(cx);
                let opened = gpui::open_window(
                    gpui::WindowOptions {
                        window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                        window_min_size: Some(gpui::size(px(680.), px(480.))),
                        window_decorations: Some(gpui::WindowDecorations::Client),
                        app_id: Some("ene-client".into()),
                        titlebar: None,
                        focus: true,
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| cx.new(|cx| SettingsWindow::new(source, window, cx)),
                );
                match opened {
                    Ok((handle, _)) => owner.update(cx, |owner, cx| {
                        owner.settings_window = Some(handle);
                        owner.settings_opening = false;
                        owner.sync_awaiting();
                        cx.notify();
                    }),
                    Err(_) => owner.update(cx, |owner, cx| {
                        owner.settings_opening = false;
                        owner.notice = "設定ウィンドウを開けませんでした。".into();
                        cx.notify();
                    }),
                }
            });
        })
        .detach();
    }
}

/// Raises the pod once, when it is shown, instead of on every frame.
///
/// The raise is a native window change, so it waits for the current update to
/// end: its window messages cannot borrow the app while the update holds it.
fn raise_pod(window: &GpuiWindow, cx: &mut Context<Window>) {
    #[cfg(windows)]
    if let Some(pod) = ene_platform_os::window::PodWindow::for_window(window) {
        click_through::after_update(cx, window, move || pod.keep_topmost());
    }
    #[cfg(not(windows))]
    let _unused = (window, cx);
}

/// The studio opens on the left so the centred avatar stays unobstructed.
fn settings_window_bounds(cx: &gpui::App) -> gpui::Bounds<gpui::Pixels> {
    let default_size = gpui::size(px(820.), px(720.));
    if let Some(display) = cx.primary_display() {
        let visible = display.bounds();
        let width = px(820.).min((visible.size.width - px(96.)).max(px(680.)));
        let height = px(740.).min((visible.size.height - px(96.)).max(px(480.)));
        if visible.size.width >= px(1240.) {
            return gpui::Bounds::new(
                gpui::point(visible.origin.x + px(48.), visible.origin.y + px(44.)),
                gpui::size(width, height),
            );
        }
        return gpui::Bounds::centered(Some(display.id()), gpui::size(width, height), cx);
    }
    gpui::Bounds::centered(None, default_size, cx)
}

impl Render for Window {
    fn render(&mut self, window: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        if self.connected {
            self.onboarding.bind_name(&self.companion, window, cx);
        }
        if let Some(renderer) = &self.renderer {
            renderer.activity(&self.companion, activity_of(layout::pod_status(self)));
        }
        let desired = layout::desired_size(self);
        layout::apply_size(self, desired, window, cx);
        // This frame records the boxes it paints; the rest stays click-through.
        self.painted.clear();
        pod::root_frame(self, cx)
    }
}

/// Maps the badge state onto the avatar's activity.
fn activity_of(status: layout::PodStatus) -> crate::overlay::core::behavior::Activity {
    use crate::overlay::core::behavior::Activity;
    match status.state() {
        layout::PodState::Connecting | layout::PodState::Offline => Activity::Offline,
        layout::PodState::Approval => Activity::Approval,
        layout::PodState::Listening => Activity::Listening,
        layout::PodState::Sending | layout::PodState::Streaming => Activity::Thinking,
        layout::PodState::Onboarding | layout::PodState::Speaking | layout::PodState::Idle => {
            Activity::Idle
        }
    }
}

struct SettingsWindow {
    owner: Entity<Window>,
    _observe: Subscription,
    _inputs: [Subscription; 2],
}

impl SettingsWindow {
    fn new(owner: Entity<Window>, window: &mut GpuiWindow, cx: &mut Context<Self>) -> Self {
        window.set_window_title("設定 — ene");
        let inputs = owner.update(cx, |owner, cx| {
            let config = owner.config.clone();
            owner.settings.bind_window(window, cx, &config);
            owner.settings.remote_inputs()
        });
        let mut connected = owner.read(cx).connected;
        let observe = cx.observe_in(&owner, window, move |_, owner, studio, cx| {
            let online = owner.read(cx).connected;
            if connected && !online {
                use gpui::component::WindowExt as _;
                studio.close_all_dialogs(cx);
            }
            connected = online;
            cx.notify();
        });
        Self {
            owner,
            _observe: observe,
            _inputs: inputs.map(|input| cx.observe(&input, |_, _, cx| cx.notify())),
        }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let font = resolve_ui_font_family(cx);
        self.owner.update(cx, |owner, cx| {
            div()
                .size_full()
                .v_flex()
                .font_family(font)
                .bg(theme.bg_surface)
                .text_color(theme.ink)
                .child(div().flex_1().min_h_0().child(owner.settings.render(
                    cx,
                    &owner.voice,
                    &owner.snapshot,
                    crate::settings::Studio {
                        companion_id: &owner.companion,
                        local: &owner.local,
                        watch_available: owner.watch_available,
                        managed: owner.managed_host,
                        pod_visible: owner.pod_visible,
                        connected: owner.connected,
                    },
                )))
                .when(!owner.notice.is_empty(), |content| {
                    content.child(
                        div()
                            .px_4()
                            .py_2()
                            .bg(theme.amber_soft)
                            .text_color(theme.amber_fg)
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().flex_1().text_sm().child(owner.notice.clone()))
                            .child(crate::ui::widgets::circle_icon_button(
                                "settings-dismiss-notice",
                                crate::ui::widgets::CircleButtonStyle::new(
                                    Icon::Close,
                                    "通知を閉じる",
                                    28.,
                                    14.,
                                ),
                                &theme,
                                crate::ui::widgets::deferred(cx, |owner, _, cx| {
                                    owner.clear_notice();
                                    cx.notify();
                                }),
                            )),
                    )
                })
        })
    }
}

pub(crate) fn value(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::{Awaited, Waiting};

    /// The flag a plugin's `ene.desktop.awaitingUser()` guard reads follows the
    /// approvals list, the settings window and the first-run setup, both ways.
    ///
    /// It is reported from state on every change, so this walks the same states
    /// the window reports rather than any event that sets it.
    #[test]
    fn the_guard_flag_follows_the_cards_and_the_settings() {
        let awaiting = Awaited::default();
        let mut waiting = Waiting::default();

        // Nothing is shown, so a plugin may change things.
        waiting.report(&awaiting);
        assert!(!awaiting.get());

        // A card arrives: a decision waits, even with the pod collapsed or the
        // card scrolled away.
        waiting.approvals = true;
        waiting.report(&awaiting);
        assert!(awaiting.get());

        // The settings opens and closes while that card still waits: the card
        // alone keeps every companion's operations refused.
        waiting.settings = true;
        waiting.report(&awaiting);
        assert!(awaiting.get());
        waiting.settings = false;
        waiting.report(&awaiting);
        assert!(awaiting.get());

        // Answering the last card, or the host removing it, frees them again.
        waiting.approvals = false;
        waiting.report(&awaiting);
        assert!(!awaiting.get());

        // The settings alone asks for providers, plugin switches and the
        // confirmations for removing data.
        waiting.settings = true;
        waiting.report(&awaiting);
        assert!(awaiting.get());
        // Closed from its title bar, like any other window.
        waiting.settings = false;
        waiting.report(&awaiting);
        assert!(!awaiting.get());

        // The first-run setup in the bubble asks who the companion is and which
        // model it speaks with.
        waiting.onboarding = true;
        waiting.report(&awaiting);
        assert!(awaiting.get());
        waiting.onboarding = false;
        waiting.report(&awaiting);
        assert!(!awaiting.get());
    }
}
