//! What each model role is: the model it calls, the role that stands in when
//! it has none, and the names the host and the desktop show.
//!
//! The role enum is generated from the contract, so the knowledge about it
//! lives here as an inherent implementation: a role added to the contract
//! stops compiling until it is classified.

use crate::model_selection::Role;

/// The kind of model a role calls, which decides the providers that can serve
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelKind {
    Language,
    Embedding,
    Synthesis,
    Transcription,
}

impl ModelKind {
    /// The roles a model of this kind can fill, in [`Role::ASSIGNABLE`] order.
    pub fn roles(self) -> impl Iterator<Item = Role> {
        Role::ASSIGNABLE
            .iter()
            .copied()
            .filter(move |role| role.kind() == Some(self))
    }
}

impl Role {
    /// Every assignable role, in the order the owner sees them.
    pub const ASSIGNABLE: &'static [Role] = &[
        Role::Dialogue,
        Role::QuickReply,
        Role::Work,
        Role::Perception,
        Role::Reflection,
        Role::Policy,
        Role::Embedding,
        Role::Synthesis,
        Role::Transcription,
    ];

    /// The kind of model this role calls; `None` only for `Unspecified`.
    pub const fn kind(self) -> Option<ModelKind> {
        match self {
            Self::Dialogue
            | Self::QuickReply
            | Self::Work
            | Self::Perception
            | Self::Reflection
            | Self::Policy => Some(ModelKind::Language),
            Self::Embedding => Some(ModelKind::Embedding),
            Self::Synthesis => Some(ModelKind::Synthesis),
            Self::Transcription => Some(ModelKind::Transcription),
            Self::Unspecified => None,
        }
    }

    /// Whether calls carry a reasoning effort, which only a language model has.
    pub const fn reasons(self) -> bool {
        matches!(self.kind(), Some(ModelKind::Language))
    }

    /// The roles whose model stands in when this role has none, in order.
    pub const fn fallbacks(self) -> &'static [Role] {
        match self {
            Self::Reflection | Self::Perception | Self::Work => &[Role::Dialogue],
            Self::Policy => &[Role::Work, Role::Dialogue],
            // The quick reply has no fallback: a companion without one answers
            // with the head alone, so a turn never waits on the head's model
            // twice.
            Self::QuickReply
            | Self::Dialogue
            | Self::Embedding
            | Self::Synthesis
            | Self::Transcription
            | Self::Unspecified => &[],
        }
    }

    /// The name the settings and the prompt cache keys spell this role with.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dialogue => "dialogue",
            Self::QuickReply => "quick_reply",
            Self::Work => "work",
            Self::Perception => "perception",
            Self::Reflection => "reflection",
            Self::Policy => "policy",
            Self::Embedding => "embedding",
            Self::Synthesis => "synthesis",
            Self::Transcription => "transcription",
            Self::Unspecified => "unspecified",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buffa::Enumeration as _;

    #[test]
    fn every_assignable_role_is_classified_once() {
        let mut seen = Vec::new();
        for role in Role::ASSIGNABLE {
            assert!(role.kind().is_some(), "{role:?}");
            assert!(!seen.contains(role), "{role:?} is listed twice");
            seen.push(*role);
        }
        assert_eq!(seen.len(), Role::ASSIGNABLE.len());
    }

    #[test]
    fn assignable_covers_every_known_role() {
        for number in 1..=9 {
            let role = Role::from_i32(number).expect("a known role");
            assert!(
                Role::ASSIGNABLE.contains(&role),
                "{role:?} is not assignable"
            );
        }
        assert!(!Role::ASSIGNABLE.contains(&Role::Unspecified));
        assert!(Role::Unspecified.kind().is_none());
    }

    #[test]
    fn language_is_what_a_conversation_needs() {
        let language: Vec<_> = ModelKind::Language.roles().collect();
        assert!(language.contains(&Role::QuickReply));
        assert!(language.contains(&Role::Dialogue));
        assert_eq!(
            language.len(),
            Role::ASSIGNABLE
                .iter()
                .filter(|role| role.reasons())
                .count()
        );
        assert!(!Role::Embedding.reasons());
        assert!(!Role::Synthesis.reasons());
        assert!(!Role::Transcription.reasons());
    }

    #[test]
    fn only_the_shared_roles_stand_in_for_another() {
        assert_eq!(Role::Work.fallbacks(), [Role::Dialogue].as_slice());
        assert_eq!(Role::Perception.fallbacks(), [Role::Dialogue].as_slice());
        assert_eq!(Role::Reflection.fallbacks(), [Role::Dialogue].as_slice());
        assert_eq!(
            Role::Policy.fallbacks(),
            [Role::Work, Role::Dialogue].as_slice()
        );
        // The quick reply is opt-in: it never borrows another role's model.
        assert_eq!(Role::QuickReply.fallbacks(), [].as_slice());
        assert_eq!(Role::Dialogue.fallbacks(), [].as_slice());
        assert_eq!(Role::Unspecified.fallbacks(), [].as_slice());
    }

    #[test]
    fn every_role_names_itself() {
        assert_eq!(Role::Dialogue.name(), "dialogue");
        assert_eq!(Role::QuickReply.name(), "quick_reply");
        assert_eq!(Role::Policy.name(), "policy");
        assert_eq!(Role::Transcription.name(), "transcription");
        assert_eq!(Role::Unspecified.name(), "unspecified");
    }
}
