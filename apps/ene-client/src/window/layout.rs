//! Pod geometry and the single Japanese status word shown on the berry badge.

use super::*;

/// Width of the floating pod in every mode.
pub(crate) const POD_WIDTH: f32 = 444.;
/// Shortest mini bubble: one speech line above the capsule composer.
pub(crate) const MINI_MIN_HEIGHT: f32 = 232.;
/// Tallest the mini bubble grows before the transcript takes over.
pub(super) const MINI_MAX_HEIGHT: f32 = 400.;
/// Height reserved while approvals are pending; their buttons must never clip.
///
/// The details of a card scroll, so this is a floor that leaves room for one
/// card's answers and the dock at any display the window can be shown on.
pub(super) const APPROVAL_HEIGHT: f32 = 440.;
/// Room the opened argument panel adds before the details have to scroll.
const APPROVAL_ARGUMENTS_HEIGHT: f32 = 140.;
/// Everything around a card's answers: the dock, the pod's padding, the panel
/// chrome, the card's padding and the height of its answers.
const APPROVAL_CHROME: f32 = 292.;
/// Height the companion switcher popover needs to stay fully visible.
pub(super) const POPOVER_HEIGHT: f32 = 420.;
/// Expanded chat.
pub(super) const EXPANDED_HEIGHT: f32 = 540.;
/// First-run setup, which is the tallest the bubble gets.
///
/// Its actions are pinned below the scrolling form, so this is the room the
/// form gets on a tall display rather than the height of the whole panel.
pub(super) const ONBOARDING_HEIGHT: f32 = 560.;
/// What an open setup form asks for, when the display has the height.
const ONBOARDING_FORM_HEIGHT: f32 = 660.;
/// Everything around the scrolling part of the first-run setup: the dock, the
/// pod's padding, the panel chrome and the pinned actions.
const ONBOARDING_CHROME: f32 = 230.;
/// The bare dock: padding, the badge row and the composer capsule.
pub(crate) const DOCK_HEIGHT: f32 = 112.;
/// The panel shell around a docked strip: badge overlap, padding, drag strip.
const DOCK_PANEL_CHROME: f32 = 70.;
/// One strip inside the docked panel: a notice, a banner or the greeting.
const DOCK_PANEL_ROW: f32 = 40.;

/// The one state the badge is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PodState {
    Connecting,
    Offline,
    Approval,
    Onboarding,
    Speaking,
    Sending,
    Streaming,
    Listening,
    Idle,
}

impl PodState {
    /// The status word this state shows on the badge.
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Connecting => "接続中",
            Self::Offline => "未接続",
            Self::Approval => "確認待ち",
            Self::Onboarding => "初期設定",
            Self::Speaking => "発話中",
            Self::Sending => "送信中",
            Self::Streaming => "返答を考え中",
            Self::Listening => "音声入力中",
            Self::Idle => "待機中",
        }
    }

    /// The status dot tint paired with the word.
    pub(super) fn tint(self, theme: &Theme) -> gpui::Hsla {
        match self {
            PodState::Approval | PodState::Offline => theme.danger,
            PodState::Connecting | PodState::Sending | PodState::Streaming => theme.amber,
            PodState::Onboarding | PodState::Speaking | PodState::Listening | PodState::Idle => {
                theme.mint
            }
        }
    }
}

/// Everything the badge's status word depends on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PodStatus {
    pub connected: bool,
    pub ever_connected: bool,
    pub approvals: bool,
    pub onboarding: bool,
    pub speaking: bool,
    pub sending: bool,
    pub streaming: bool,
    pub listening: bool,
}

impl PodStatus {
    /// The most urgent state this status resolves to.
    pub(super) fn state(self) -> PodState {
        if !self.connected {
            return if self.ever_connected {
                PodState::Offline
            } else {
                PodState::Connecting
            };
        }
        if self.approvals {
            return PodState::Approval;
        }
        if self.onboarding {
            return PodState::Onboarding;
        }
        if self.speaking {
            return PodState::Speaking;
        }
        if self.sending {
            return PodState::Sending;
        }
        if self.streaming {
            return PodState::Streaming;
        }
        if self.listening {
            return PodState::Listening;
        }
        PodState::Idle
    }
}

pub(super) fn approvals_pending(window: &Window) -> bool {
    !window.snapshot.approvals.is_empty()
}

pub(super) fn pod_status(window: &Window) -> PodStatus {
    PodStatus {
        connected: window.connected,
        ever_connected: window.ever_connected,
        approvals: approvals_pending(window),
        onboarding: onboarding_companion(window).is_some(),
        speaking: window.playback.speaking(),
        sending: window.draft.as_ref().is_some_and(|draft| draft.sending),
        streaming: window.conversation().running(),
        listening: !window.voice.interim_text.is_empty() || window.voice.gate_open,
    }
}

/// The companion whose dialogue model is still unset, if setup is owed.
pub(super) fn onboarding_companion(window: &Window) -> Option<&w::Companion> {
    if !window.connected {
        return None;
    }
    window.snapshot.companions.iter().find(|item| {
        item.id == window.companion
            && !item
                .models
                .iter()
                .any(|model| model.role == w::model_selection::Role::Dialogue)
    })
}

pub(super) fn companion_name(window: &Window) -> String {
    window
        .snapshot
        .companions
        .iter()
        .find(|item| item.id == window.companion)
        .map_or_else(|| "ene".to_owned(), |item| item.name.clone())
}

/// How many strips the docked mini panel holds, which is zero when the dock
/// can be just the badge and the composer.
fn dock_rows(window: &Window) -> usize {
    [
        !window.notice.is_empty(),
        window.draft.as_ref().is_some_and(|draft| !draft.sending),
        chat::offers_greeting(window),
    ]
    .into_iter()
    .filter(|row| *row)
    .count()
}

/// Whether the pod shows its panel above the composer.
///
/// Without a head bubble the panel is where the companion speaks, so it is
/// always there. With one, the docked pod shrinks to the badge and composer
/// unless something needs reading or a click.
pub(super) fn panel_shown(window: &Window) -> bool {
    !bubble::detached(window)
        || !window.connected
        || window.expanded
        || approvals_pending(window)
        || onboarding_companion(window).is_some()
        || dock_rows(window) > 0
}

/// The size the pod asks the window for, before clamping.
///
/// Mini mode grows with its speech text, but approvals, the switcher
/// popover and onboarding each need room the speech estimate cannot see.
pub(super) fn desired_size(window: &Window) -> gpui::Size<gpui::Pixels> {
    if onboarding_companion(window).is_some() {
        return gpui::size(px(POD_WIDTH), px(onboarding_height(window)));
    }
    if window.expanded {
        return gpui::size(px(POD_WIDTH), px(EXPANDED_HEIGHT));
    }
    let mut height = if bubble::detached(window) {
        let rows = dock_rows(window);
        if rows == 0 {
            DOCK_HEIGHT
        } else {
            DOCK_HEIGHT + DOCK_PANEL_CHROME + rows as f32 * DOCK_PANEL_ROW
        }
    } else {
        mini_height(window)
    };
    if !window.connected {
        height = height.max(280.);
    }
    if approvals_pending(window) {
        height = height.max(approval_height(window));
    }
    if window.menu_open {
        height = height.max(POPOVER_HEIGHT);
    }
    if !chat::for_companion(window).is_empty() {
        height += 28.;
    }
    gpui::size(px(POD_WIDTH), px(height))
}

/// The height the current approval needs, and the room its answers must keep.
///
/// The answers of a pending card are pinned below its scrolling details, so the
/// window only has to be tall enough for them and for the opened arguments.
pub(super) fn approval_height(window: &Window) -> f32 {
    let expanded = window
        .snapshot
        .approvals
        .first()
        .is_some_and(|card| window.expanded_approvals.contains(&card.id));
    approval_height_for(expanded)
}

/// [`approval_height`] for a card whose arguments are open or closed.
fn approval_height_for(arguments_open: bool) -> f32 {
    let height = if arguments_open {
        APPROVAL_HEIGHT + APPROVAL_ARGUMENTS_HEIGHT
    } else {
        APPROVAL_HEIGHT
    };
    // The window is never taller than the display, so a short one still has to
    // leave room for the answers.
    height.max(APPROVAL_CHROME)
}

/// The height the first-run setup asks for.
///
/// The window is clamped to the display, so a short one keeps the form and its
/// pinned actions inside the room it has; an open form gets more when it can.
pub(super) fn onboarding_height(window: &Window) -> f32 {
    onboarding_height_for(window.settings.setup_step(&window.companion).is_some())
}

/// [`onboarding_height`] for a setup form that is open or closed.
fn onboarding_height_for(form_open: bool) -> f32 {
    let height = if form_open {
        ONBOARDING_FORM_HEIGHT
    } else {
        ONBOARDING_HEIGHT
    };
    height.max(ONBOARDING_CHROME)
}

/// The mini bubble height estimated from the visible speech text.
fn mini_height(window: &Window) -> f32 {
    let text = chat::latest_speech(window);
    let lines = text
        .lines()
        .map(|line| line.chars().count().max(1).div_ceil(24))
        .sum::<usize>()
        .clamp(2, 7);
    let mut height = MINI_MIN_HEIGHT + (lines.saturating_sub(2) as f32) * 20.;
    if !window.notice.is_empty() {
        height += 34.;
    }
    height.clamp(MINI_MIN_HEIGHT, MINI_MAX_HEIGHT)
}

/// Resizes the window for `desired`, keeping the bottom edge anchored.
///
/// The pod grows upward from its bottom-right corner, so a resize that only
/// set a new height would push the composer off the screen edge.
pub(super) fn apply_size(
    window: &mut Window,
    desired: gpui::Size<gpui::Pixels>,
    gpui_window: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    // A minimized window restores its previous frame. Apply pending size
    // changes when it is visible again so the cached size matches that frame.
    if !window.pod_visible || (cfg!(windows) && !gpui_window.is_visible()) {
        return;
    }
    if window.last_size == desired {
        // GPUI resizes asynchronously on Windows and X11. The resize event redraws
        // us with the actual viewport, which may be a frame later than the request.
        #[cfg(any(windows, target_os = "linux"))]
        if let Some((bottom, requested)) = window.resize_anchor
            && gpui_window
                .viewport_size()
                .to_device_pixels(gpui_window.scale_factor())
                == requested.to_device_pixels(gpui_window.scale_factor())
            && let Some(pod) = ene_platform_os::window::PodWindow::for_window(gpui_window)
        {
            window.resize_anchor = None;
            // The move belongs to the window procedure, so it waits for this update.
            click_through::after_update(cx, gpui_window, move || pod.anchor_bottom(bottom));
        }
        return;
    }
    window.last_size = desired;
    let requested = gpui_window.display(cx).map_or(desired, |display| {
        desired.min(&display.visible_bounds().size)
    });
    // Wayland has no X11 handle and places the window itself.
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(pod) = ene_platform_os::window::PodWindow::for_window(gpui_window) {
        let bottom = window
            .resize_anchor
            .map(|(bottom, _)| bottom)
            .or_else(|| pod.bottom());
        window.resize_anchor = bottom.map(|bottom| (bottom, requested));
    }
    // Wayland must commit the current frame before changing its window geometry.
    #[cfg(target_os = "linux")]
    gpui_window.defer(cx, move |window, _| window.resize(requested));
    #[cfg(not(target_os = "linux"))]
    gpui_window.resize(requested);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status that resolves to exactly `state` and nothing more urgent.
    fn status_of(state: PodState) -> PodStatus {
        PodStatus {
            connected: !matches!(state, PodState::Connecting | PodState::Offline),
            ever_connected: state == PodState::Offline,
            approvals: state == PodState::Approval,
            onboarding: state == PodState::Onboarding,
            speaking: state == PodState::Speaking,
            sending: state == PodState::Sending,
            streaming: state == PodState::Streaming,
            listening: state == PodState::Listening,
        }
    }

    /// Every badge state in resolution order.
    const STATES: [PodState; 9] = [
        PodState::Connecting,
        PodState::Offline,
        PodState::Approval,
        PodState::Onboarding,
        PodState::Speaking,
        PodState::Sending,
        PodState::Streaming,
        PodState::Listening,
        PodState::Idle,
    ];

    /// The badge must be able to say all nine states, each with its own word.
    #[test]
    fn every_pod_state_has_its_own_status_word() {
        let mut words: Vec<&str> = STATES.iter().map(|state| state.word()).collect();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), STATES.len());
        for state in STATES {
            assert_eq!(status_of(state).state(), state);
        }
    }

    /// A state keeps the badge while every state below it is also true.
    #[test]
    fn a_state_outranks_every_state_below_it() {
        for (index, state) in STATES.iter().enumerate() {
            let mut status = status_of(*state);
            for lower in STATES.iter().skip(index + 1) {
                status = with_live_flag(status, *lower);
            }
            assert_eq!(status.state(), *state);
        }
    }

    /// Adds one live flag without touching the connection flags.
    fn with_live_flag(mut status: PodStatus, state: PodState) -> PodStatus {
        status.approvals |= state == PodState::Approval;
        status.onboarding |= state == PodState::Onboarding;
        status.speaking |= state == PodState::Speaking;
        status.sending |= state == PodState::Sending;
        status.streaming |= state == PodState::Streaming;
        status.listening |= state == PodState::Listening;
        status
    }

    /// The reserved height leaves room for one card's answers and the dock, so
    /// a pending approval can always be answered, even on the shortest display
    /// the window is ever clamped to.
    #[test]
    fn answers_of_a_pending_approval_keep_their_room() {
        const SHORTEST_DISPLAY: f32 = 600.;
        let closed = approval_height_for(false).min(SHORTEST_DISPLAY);
        let opened = approval_height_for(true).min(SHORTEST_DISPLAY);
        assert!(closed >= APPROVAL_CHROME);
        assert!(opened >= APPROVAL_CHROME);
        assert!(opened > closed);
    }

    /// The first-run actions are pinned below the form, so the reserved height
    /// has to leave room for them and the dock on any display the pod is shown
    /// on, whether the setup form is open or not.
    #[test]
    fn setup_actions_keep_their_room() {
        const SHORTEST_DISPLAY: f32 = 600.;
        let closed = onboarding_height_for(false).min(SHORTEST_DISPLAY);
        let opened = onboarding_height_for(true).min(SHORTEST_DISPLAY);
        assert!(closed >= ONBOARDING_CHROME);
        assert!(opened >= ONBOARDING_CHROME);
        assert!(opened > closed);
    }
}
