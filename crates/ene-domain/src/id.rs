//! Identifiers short and plain enough for a path, a header or a log.
//!
//! The newtypes are transparent strings: validation happens where an identifier
//! enters the system ([`validate_slug`], [`validate_plugin_id`]), so the types
//! themselves stay cheap to build, send and store.

use anyhow::ensure;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Whether `id` is a slug: non-empty, at most 64 characters, ASCII
/// alphanumeric, `-` or `_`, and starting with an alphanumeric.
pub fn validate_slug(id: &str) -> anyhow::Result<()> {
    ensure!(!id.is_empty(), "identifier must not be empty");
    ensure!(
        id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()),
        "identifier must start with an ASCII alphanumeric"
    );
    ensure!(
        id.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "identifier may only contain ASCII alphanumerics, `-` and `_`"
    );
    ensure!(id.len() <= 64, "identifier must be at most 64 characters");
    Ok(())
}

/// Whether `id` is a plugin id: lowercase ASCII letters, digits, `.` and `-`,
/// starting and ending with an alphanumeric, with no `..`.
pub fn validate_plugin_id(id: &str) -> anyhow::Result<()> {
    ensure!(!id.is_empty(), "plugin id must not be empty");
    ensure!(
        id.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')),
        "plugin id may only contain lowercase ASCII letters, digits, `.` and `-`"
    );
    ensure!(
        id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
            && id.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric()),
        "plugin id must start and end with an alphanumeric"
    );
    ensure!(!id.contains(".."), "plugin id must not contain `..`");
    Ok(())
}

/// A transparent string newtype for one kind of identifier.
macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// The identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }
    };
}

/// An identifier backed by a random UUID, so it needs no validation to be unique.
macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        id_type!($(#[$meta])* $name);

        impl $name {
            /// A new time-ordered identifier.
            pub fn new_uuid() -> Self {
                Self(uuid::Uuid::now_v7().to_string())
            }
        }
    };
}

id_type! {
    /// Which companion a message, turn or stimulus belongs to.
    CompanionId
}
id_type! {
    /// Which paired device a connection or token belongs to.
    ClientId
}
uuid_id! {
    /// One stored message in the master log.
    MessageId
}
uuid_id! {
    /// One dialogue turn of one companion.
    TurnId
}
uuid_id! {
    /// One user utterance a turn originates from.
    UtteranceId
}
uuid_id! {
    /// One parallel work session.
    WorkSessionId
}
uuid_id! {
    /// One run inside a work session.
    WorkRunId
}
uuid_id! {
    /// One confirmation request waiting for an answer.
    InteractionId
}
uuid_id! {
    /// One short-lived binary blob.
    BlobId
}
id_type! {
    /// Which host plugin provides a tool or setting.
    PluginId
}
uuid_id! {
    /// One tool call between the host and a node.
    CallId
}
uuid_id! {
    /// One watch rule a client asked the host to keep.
    WatchId
}
id_type! {
    /// Which provider connection a model is reached through.
    ConnectionId
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_checked() {
        for good in ["ene", "a", "my-companion_2", "0"] {
            assert!(validate_slug(good).is_ok(), "{good}");
        }
        let long = "a".repeat(65);
        for bad in ["", "-ene", "_ene", "a b", "a/b", "エネ", &long] {
            assert!(validate_slug(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plugin_ids_are_checked() {
        for good in ["ene.approval", "web-search", "a", "ene.local-runtime"] {
            assert!(validate_plugin_id(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".ene",
            "ene.",
            "-ene",
            "ene-",
            "Ene",
            "ene..approval",
            "ene_approval",
            "ene approval",
        ] {
            assert!(validate_plugin_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn uuid_ids_are_unique_and_valid_slugs() -> anyhow::Result<()> {
        let a = MessageId::new_uuid();
        let b = MessageId::new_uuid();
        assert_ne!(a, b);
        validate_slug(a.as_str())?;
        Ok(())
    }

    #[test]
    fn uuid_ids_are_version_7() -> anyhow::Result<()> {
        let id = MessageId::new_uuid();
        let uuid = uuid::Uuid::parse_str(id.as_str())?;
        assert_eq!(uuid.get_version_num(), 7);
        assert_eq!(uuid.get_version(), Some(uuid::Version::SortRand));
        Ok(())
    }

    #[test]
    fn ids_are_transparent_strings() -> anyhow::Result<()> {
        let id = CompanionId::from("ene");
        assert_eq!(id.as_str(), "ene");
        assert_eq!(id.to_string(), "ene");
        assert_eq!(serde_json::to_string(&id)?, "\"ene\"");
        assert_eq!(serde_json::from_str::<CompanionId>("\"ene\"")?, id);
        Ok(())
    }
}
