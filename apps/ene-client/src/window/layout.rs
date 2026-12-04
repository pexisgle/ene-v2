//! Pod geometry and the single Japanese status word shown on the berry badge.

use super::*;

/// Width of the floating pod in every mode.
pub(crate) const POD_WIDTH: f32 = 444.;
/// Shortest mini bubble: one speech line above the capsule composer.
pub(crate) const MINI_MIN_HEIGHT: f32 = 232.;
/// Tallest the mini bubble grows before the transcript takes over.
pub(super) const MINI_MAX_HEIGHT: f32 = 400.;
/// Height reserved while approvals are pending; their buttons must never clip.
pub(super) const APPROVAL_HEIGHT: f32 = 440.;
/// Height the companion switcher popover needs to stay fully visible.
pub(super) const POPOVER_HEIGHT: f32 = 420.;
/// Expanded chat.
pub(super) const EXPANDED_HEIGHT: f32 = 540.;
/// First-run setup, which is the tallest the bubble gets.
pub(super) const ONBOARDING_HEIGHT: f32 = 560.;

/// The one state the badge is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PodState {
    Connecting,
    Offline,
    Approval,
    Onboarding,
    Working,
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
            Self::Working => "作業中",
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
            PodState::Onboarding
            | PodState::Working
            | PodState::Speaking
            | PodState::Listening
            | PodState::Idle => theme.mint,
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
    pub working: bool,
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
        if self.working {
            return PodState::Working;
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
        working: running_work(window).is_some(),
        speaking: !window.playback.utterance.is_empty(),
        sending: window.draft.as_ref().is_some_and(|draft| draft.sending),
        streaming: window.conversation().running(),
        listening: !window.voice.interim_text.is_empty() || window.voice.gate_open,
    }
}

/// The companion id this device is actively driving, if any.
pub(super) fn running_work(window: &Window) -> Option<String> {
    window
        .snapshot
        .work
        .iter()
        .filter(|work| work.companion_id == window.companion)
        .find(|work| {
            work.runs
                .iter()
                .any(|run| run.outcome == w::Outcome::Running)
        })
        .map(|work| work.id.clone())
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

/// The size the pod asks the window for, before clamping.
///
/// Mini mode grows with its speech text, but approvals, the switcher
/// popover and onboarding each need room the speech estimate cannot see.
pub(super) fn desired_size(window: &Window) -> gpui::Size<gpui::Pixels> {
    if onboarding_companion(window).is_some() {
        return gpui::size(px(POD_WIDTH), px(ONBOARDING_HEIGHT));
    }
    if window.expanded {
        return gpui::size(px(POD_WIDTH), px(EXPANDED_HEIGHT));
    }
    let mut height = mini_height(window);
    if !window.connected {
        height = height.max(280.);
    }
    if approvals_pending(window) {
        height = height.max(APPROVAL_HEIGHT);
    }
    if window.menu_open {
        height = height.max(POPOVER_HEIGHT);
    }
    if !chat::for_companion(window).is_empty() {
        height += 28.;
    }
    gpui::size(px(POD_WIDTH), px(height))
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
    if !window.voice.interim_text.is_empty() {
        height += 30.;
    }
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
        #[cfg(target_os = "linux")]
        retry_layer_resize(window, desired, gpui_window, cx);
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
            pod.anchor_bottom(bottom);
        }
        return;
    }
    window.last_size = desired;
    #[cfg(target_os = "linux")]
    if window.layer_resizes_left.is_some() {
        window.layer_resizes_left = Some(LAYER_RESIZE_RETRIES);
    }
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

/// How often one size is requested again for a pod on the layer shell.
#[cfg(target_os = "linux")]
pub(super) const LAYER_RESIZE_RETRIES: u8 = 3;

/// Requests `desired` again when a layer surface came back at another size.
///
/// GPUI applies every layer-surface configure as the window size, so the
/// compositor's answer to an earlier `set_size` that arrives after a resize
/// request puts the pod back at its old size. The compositor echoes the latest
/// request, so asking again settles it; the bound stops a compositor that
/// insists on its own size from turning this into a resize loop.
#[cfg(target_os = "linux")]
fn retry_layer_resize(
    window: &mut Window,
    desired: gpui::Size<gpui::Pixels>,
    gpui_window: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let Some(left) = window.layer_resizes_left.filter(|left| *left > 0) else {
        return;
    };
    let requested = gpui_window.display(cx).map_or(desired, |display| {
        desired.min(&display.visible_bounds().size)
    });
    if gpui_window.viewport_size() == requested {
        return;
    }
    window.layer_resizes_left = Some(left - 1);
    gpui_window.defer(cx, move |window, _| window.resize(requested));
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
            working: state == PodState::Working,
            speaking: state == PodState::Speaking,
            sending: state == PodState::Sending,
            streaming: state == PodState::Streaming,
            listening: state == PodState::Listening,
        }
    }

    /// Every badge state in resolution order.
    const STATES: [PodState; 10] = [
        PodState::Connecting,
        PodState::Offline,
        PodState::Approval,
        PodState::Onboarding,
        PodState::Working,
        PodState::Speaking,
        PodState::Sending,
        PodState::Streaming,
        PodState::Listening,
        PodState::Idle,
    ];

    /// The badge must be able to say all ten states, each with its own word.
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
        status.working |= state == PodState::Working;
        status.speaking |= state == PodState::Speaking;
        status.sending |= state == PodState::Sending;
        status.streaming |= state == PodState::Streaming;
        status.listening |= state == PodState::Listening;
        status
    }
}
