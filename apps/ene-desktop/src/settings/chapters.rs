//! The four chapters of the settings studio.

use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Chapter {
    #[default]
    Companions,
    Connections,
    Voice,
    Device,
}

impl Chapter {
    pub(crate) const ALL: [Self; 4] = [
        Self::Companions,
        Self::Connections,
        Self::Voice,
        Self::Device,
    ];

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Companions => "companions",
            Self::Connections => "connections",
            Self::Voice => "voice",
            Self::Device => "device",
        }
    }

    pub(crate) fn from_key(key: &str) -> Self {
        match key {
            "connections" => Self::Connections,
            "voice" => Self::Voice,
            "device" => Self::Device,
            _ => Self::Companions,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Companions => "コンパニオン",
            Self::Connections => "接続",
            Self::Voice => "音声テスト",
            Self::Device => "この端末",
        }
    }

    pub(crate) const fn icon(self) -> Icon {
        match self {
            Self::Companions => Icon::Heart,
            Self::Connections => Icon::Plug,
            Self::Voice => Icon::Volume,
            Self::Device => Icon::Sliders,
        }
    }
}
