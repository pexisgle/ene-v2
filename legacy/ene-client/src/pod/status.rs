//! What the companion of the pod is up to, in one word.

use super::Pod;
use crate::{desktop::Desk, motions::Role};
use gpui::{App, component::ActiveTheme as _};

/// The most urgent thing that is going on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Connecting,
    Offline,
    Approval,
    Setup,
    Speaking,
    Sending,
    Thinking,
    Listening,
    Idle,
}

impl Status {
    pub(super) fn of(pod: &Pod, cx: &App) -> Self {
        let host = pod.host.read(cx);
        let desk = Desk::of(cx);
        let voice = desk.ears.now();
        let speaking = desk.speaker.heard().borrow().companion == pod.companion;
        [
            (!host.connected() && !host.ever_connected, Self::Connecting),
            (!host.connected(), Self::Offline),
            (!host.snapshot.approvals.is_empty(), Self::Approval),
            (pod.unready(cx).is_some(), Self::Setup),
            (speaking && !pod.companion.is_empty(), Self::Speaking),
            (
                pod.draft.as_ref().is_some_and(|draft| draft.sending),
                Self::Sending,
            ),
            (pod.conversation(cx).reply().is_some(), Self::Thinking),
            (
                voice.hearing.speech || !voice.interim.is_empty(),
                Self::Listening,
            ),
        ]
        .into_iter()
        .find_map(|(so, status)| so.then_some(status))
        .unwrap_or(Self::Idle)
    }

    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Connecting => "接続中",
            Self::Offline => "未接続",
            Self::Approval => "確認待ち",
            Self::Setup => "初期設定",
            Self::Speaking => "発話中",
            Self::Sending => "送信中",
            Self::Thinking => "返答を考え中",
            Self::Listening => "音声入力中",
            Self::Idle => "待機中",
        }
    }

    pub(super) fn color(self, cx: &App) -> gpui::Hsla {
        let theme = cx.theme();
        match self {
            Self::Offline | Self::Approval => theme.red_light,
            Self::Connecting | Self::Sending | Self::Thinking => theme.yellow_light,
            Self::Setup | Self::Speaking | Self::Listening | Self::Idle => theme.green_light,
        }
    }

    /// How an avatar plays it.
    pub(super) fn role(self) -> Option<Role> {
        match self {
            Self::Connecting | Self::Offline => Some(Role::Offline),
            Self::Approval | Self::Sending | Self::Thinking => Some(Role::Thinking),
            Self::Listening => Some(Role::Listening),
            Self::Setup | Self::Speaking | Self::Idle => None,
        }
    }
}
