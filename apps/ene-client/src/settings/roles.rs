//! The eight roles of the assignment table and the icon each one carries.

use super::*;

/// The eight roles, in the order the assignment table lists them.
pub(super) const ROLES: &[(Role, &str)] = &[
    (Role::Dialogue, "対話"),
    (Role::Work, "作業"),
    (Role::Perception, "知覚"),
    (Role::Reflection, "記憶の整理"),
    (Role::Policy, "安全判定"),
    (Role::Embedding, "埋め込み"),
    (Role::Synthesis, "音声合成"),
    (Role::Transcription, "音声認識"),
];

/// The icon the assignment table shows beside each role.
pub(super) const fn role_icon(role: Role) -> Icon {
    match role {
        Role::Dialogue => Icon::MessageCircle,
        Role::Work => Icon::SlidersVertical,
        Role::Perception => Icon::Eye,
        Role::Reflection => Icon::BookUser,
        Role::Policy => Icon::Shield,
        Role::Embedding => Icon::Search,
        Role::Synthesis => Icon::Volume2,
        Role::Transcription => Icon::Mic,
        Role::Unspecified => Icon::Plug,
    }
}
