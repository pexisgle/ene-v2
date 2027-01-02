//! What each model role is: the model it calls, the role that stands in when
//! it has none, and the names the host and the desktop show.
//!
//! The role enum is generated from the contract, so the knowledge about it
//! lives here as an inherent implementation: a role added to the contract
//! stops compiling until it is classified.

use crate::{ModelSelection, model_selection::Role};

/// The kind of model a role calls, which decides the providers that can serve
/// it. A manifest names one by this word.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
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
    const fn fallbacks(self) -> &'static [Role] {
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

    /// Whether a companion may be served by a model of its own: how it talks,
    /// works and sounds is part of who it is, and everything else is the host's
    /// machinery.
    pub const fn personal(self) -> bool {
        matches!(self, Self::Dialogue | Self::Work | Self::Synthesis)
    }

    /// Who serves this role: for the role itself and then for each one that
    /// stands in for it, the choice of the companion before the choice of the
    /// host.
    ///
    /// A companion's own choices are the roles it may serve itself, so nothing
    /// here looks at [`Role::personal`].
    pub fn serving<'a>(
        self,
        own: &'a [ModelSelection],
        host: &'a [ModelSelection],
    ) -> Option<&'a ModelSelection> {
        std::iter::once(self)
            .chain(self.fallbacks().iter().copied())
            .find_map(|role| own.iter().chain(host).find(|model| model.role == role))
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

    /// A role added to the contract is one the owner can assign.
    #[test]
    fn every_role_of_the_contract_is_assignable_once() {
        let known: Vec<Role> = (1..).map_while(Role::from_i32).collect();
        for role in &known {
            let listed = Role::ASSIGNABLE.iter().filter(|listed| *listed == role);
            assert_eq!(listed.count(), 1, "{role:?}");
        }
        assert_eq!(Role::ASSIGNABLE.len(), known.len());
    }

    /// A role can only be stood in for by one that calls the same kind of model.
    #[test]
    fn a_stand_in_calls_the_same_kind_of_model() {
        for role in Role::ASSIGNABLE {
            assert!(role.kind().is_some(), "{role:?}");
            for other in role.fallbacks() {
                assert_eq!(other.kind(), role.kind(), "{other:?} for {role:?}");
            }
        }
    }

    /// A companion says how it talks, works and sounds; every other role is the
    /// host's machinery.
    #[test]
    fn a_companion_serves_the_roles_that_make_it_itself() {
        let personal: Vec<Role> = Role::ASSIGNABLE
            .iter()
            .copied()
            .filter(|role| role.personal())
            .collect();
        assert_eq!(personal, [Role::Dialogue, Role::Work, Role::Synthesis]);
    }

    fn selection(role: Role, model: &str) -> ModelSelection {
        ModelSelection {
            role: role.into(),
            connection_id: "fixture".into(),
            model: model.into(),
            ..Default::default()
        }
    }

    /// The companion is asked first, the host after it, and a role nobody serves
    /// is served by the first of its stand-ins somebody does.
    #[test]
    fn the_companion_is_asked_before_the_host_and_stand_ins_after_both() {
        let host = [
            selection(Role::Dialogue, "host dialogue"),
            selection(Role::Work, "host work"),
        ];
        let own = [
            selection(Role::Dialogue, "own dialogue"),
            selection(Role::Synthesis, "own voice"),
        ];
        let served = |role: Role| role.serving(&own, &host).map(|model| model.model.clone());
        assert_eq!(
            served(Role::Dialogue).as_deref(),
            Some("own dialogue"),
            "the companion says how it talks"
        );
        assert_eq!(
            served(Role::Work).as_deref(),
            Some("host work"),
            "the host's work model stands in over the companion's dialogue"
        );
        assert_eq!(
            served(Role::Policy).as_deref(),
            Some("host work"),
            "safety is judged by whoever works, when nothing judges it"
        );
        assert_eq!(served(Role::Synthesis).as_deref(), Some("own voice"));
        assert_eq!(
            served(Role::Embedding),
            None,
            "an embedding has no stand-in at all"
        );
        assert_eq!(
            Role::Work
                .serving(&own, &[])
                .map(|model| model.model.as_str()),
            Some("own dialogue"),
            "without a work model anywhere, the companion's dialogue works"
        );
        assert_eq!(
            Role::QuickReply.serving(&own, &host),
            None,
            "a quick reply never borrows another role's model"
        );
    }
}
