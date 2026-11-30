mod approvals;
mod attachments;
mod chat;
mod composer;
mod controls;
mod events;
mod layout;
mod menu;
mod pod;
mod preferences;
mod render;
mod voice;

use crate::{
    Local,
    network::{Action, Update, mutation},
    renderer::Renderer,
    settings::Settings,
    sound::{Capture, Playback, VoiceDiagnostics, VoiceEvent},
    ui::{
        icons::{Icon, icon},
        theme::{Theme, companion_palette, resolve_ui_font_family},
        widgets::Tone,
    },
};
use ene_rpc::{self as w, event::Payload};
use gpui::component::input::{Input, InputEvent, InputState};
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
    actions: mpsc::Sender<Action>,
    snapshot: w::Snapshot,
    cursor: Option<w::Cursor>,
    companion: String,
    history: HashMap<String, Timeline>,
    working: Option<String>,
    partial: String,
    connected: bool,
    ever_connected: bool,
    notice: String,
    settings_conflict: bool,
    input: Entity<InputState>,
    _input_subscription: Subscription,
    draft: Option<Draft>,
    attachments: HashMap<String, Vec<attachments::Attachment>>,
    expanded_approvals: HashSet<String>,
    settings: Settings,
    pub(crate) onboarding: crate::onboarding::Onboarding,
    settings_window: Option<gpui::AnyWindowHandle>,
    /// The pod window itself, so the studio can hide and re-show it.
    pod_window: Option<gpui::AnyWindowHandle>,
    pod_visible: bool,
    expanded: bool,
    menu_open: bool,
    managed_host: bool,
    config: PathBuf,
    local: Local,
    renderer: Option<Renderer>,
    playback: Playback,
    capture: Option<Capture>,
    voice: VoiceDiagnostics,
    events: mpsc::UnboundedSender<VoiceEvent>,
    last_size: gpui::Size<gpui::Pixels>,
    tail_left: bool,
}

pub(crate) struct WindowInit {
    pub actions: mpsc::Sender<Action>,
    pub updates: mpsc::Receiver<Update>,
    pub renderer: Option<Renderer>,
    pub config: PathBuf,
    pub local: Local,
    pub managed_host: bool,
    pub events: mpsc::UnboundedSender<VoiceEvent>,
    pub frame: std::sync::Arc<ene_client_core::frame::AvatarFrameState>,
}

#[derive(Default)]
struct Timeline {
    messages: BTreeMap<u64, w::Message>,
    next_before: Option<u64>,
}

struct Draft {
    input: String,
    files: Vec<attachments::Attachment>,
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
            events,
            frame,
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
                        chat::send_text(this, cx);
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
        let playback = Playback::new(frame);
        Self {
            actions,
            snapshot: w::Snapshot::default(),
            cursor: None,
            companion: String::new(),
            history: HashMap::new(),
            working: None,
            partial: String::new(),
            connected: false,
            ever_connected: false,
            notice: String::new(),
            settings_conflict: false,
            input,
            _input_subscription: input_subscription,
            draft: None,
            attachments: HashMap::new(),
            expanded_approvals: HashSet::new(),
            settings,
            onboarding,
            settings_window: None,
            pod_window: Some(window.window_handle()),
            pod_visible: true,
            expanded: false,
            menu_open: false,
            managed_host,
            config,
            local,
            renderer,
            playback,
            capture: None,
            voice: VoiceDiagnostics::default(),
            events,
            tail_left: false,
            last_size: gpui::size(px(layout::POD_WIDTH), px(layout::MINI_MIN_HEIGHT)),
        }
    }

    pub(crate) fn tray_action(
        &mut self,
        action: &crate::tray::Action,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        use crate::tray::Action;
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
                self.anchor_avatar(*position, cx);
                tracing::debug!(%monitor, "opened avatar menu");
            }
            Action::AvatarHead {
                character,
                position,
            } => {
                if self.companion == *character {
                    self.anchor_avatar(*position, cx);
                }
                return;
            }
            Action::AvatarFiles { character, paths } => {
                attachments::add(self, character.clone(), paths.clone(), cx);
                self.pod_visible = true;
                cx.activate(true);
                window.activate_window();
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
                cx.activate(true);
                window.activate_window();
            }
            Action::Hide => window.minimize_window(),
            Action::ToggleAutoMic => voice::toggle_auto_mic(self, cx),
            Action::Mute => voice::toggle_speaker(self),
            Action::Center => self.center_avatar(cx),
            Action::Quit => cx.quit(),
        }
        cx.notify();
    }

    fn anchor_avatar(&mut self, position: [i32; 2], cx: &mut Context<Self>) {
        #[cfg(windows)]
        if let Some(left) =
            ene_platform_os::window::PodWindow::current().and_then(|pod| pod.anchor_near(position))
            && self.tail_left != left
        {
            self.tail_left = left;
            cx.notify();
        }
        #[cfg(not(windows))]
        let _unused = (position, cx);
    }

    pub(crate) fn center_avatar(&self, cx: &mut Context<Self>) {
        if let Some(renderer) = self.renderer.clone() {
            let character = self.companion.clone();
            cx.spawn(async move |_, _| {
                let _result = renderer
                    .command(ene_client_core::avatar::Command::Center {
                        character,
                        monitor: None,
                    })
                    .await;
            })
            .detach();
        }
    }

    fn apply(&mut self, update: Update, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        events::apply_update(self, update, window, cx);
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

    /// Switches the visible companion and reloads its page of history.
    pub(super) fn select_companion(&mut self, companion: String, cx: &mut Context<Self>) {
        self.companion.clone_from(&companion);
        self.partial.clear();
        self.working = None;
        self.menu_open = false;
        self.submit(Action::History(companion, 0));
        cx.notify();
    }
}

pub(crate) fn value(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}
