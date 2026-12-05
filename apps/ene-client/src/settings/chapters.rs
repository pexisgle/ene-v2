//! The three chapters of the settings studio.

use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Chapter {
    #[default]
    Companions,
    Connections,
    Device,
}

impl Chapter {
    pub(crate) const ALL: [Self; 3] = [Self::Companions, Self::Connections, Self::Device];

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Companions => "companions",
            Self::Connections => "connections",
            Self::Device => "device",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Companions => "コンパニオン",
            Self::Connections => "接続",
            Self::Device => "この端末",
        }
    }

    pub(crate) const fn icon(self) -> Icon {
        match self {
            Self::Companions => Icon::Heart,
            Self::Connections => Icon::Plug,
            Self::Device => Icon::SlidersVertical,
        }
    }
}
