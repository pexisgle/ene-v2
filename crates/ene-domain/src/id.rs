//! Identifiers short and plain enough for a path, a header or a log.
//!
//! The newtypes are transparent strings: validation happens where an identifier
//! enters the system ([`validate_slug`], [`validate_plugin_id`]), so the types
//! themselves stay cheap to build, send and store.

use anyhow::ensure;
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
        id_type!($(#[$meta])* ; [] $name);
    };
    ($(#[$meta:meta])* ; [$($schema:meta)*] $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone,
            Debug,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
            utoipa::ToSchema
        )]
        #[serde(transparent)]
        $(#[$schema])*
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
        id_type!($(#[$meta])* ; [schema(format = "uuid")] $name);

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
    /// One short-lived binary blob.
    BlobId
}
id_type! {
    /// Which host plugin provides a tool or setting.
    PluginId
}
id_type! {
    /// Which provider connection a model is reached through.
    ConnectionId
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_plugin_ids_are_checked() {
        let long = "a".repeat(65);
        for good in ["ene", "a", "my-companion_2", "0"] {
            assert!(validate_slug(good).is_ok(), "slug {good}");
        }
        for bad in ["", "-ene", "_ene", "a b", "a/b", "エネ", &long] {
            assert!(validate_slug(bad).is_err(), "slug {bad}");
        }
        for good in ["ene.approval", "web-search", "a", "ene.local-runtime"] {
            assert!(validate_plugin_id(good).is_ok(), "plugin id {good}");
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
            assert!(validate_plugin_id(bad).is_err(), "plugin id {bad}");
        }
    }

    #[test]
    fn a_new_id_is_unique_and_a_slug() -> anyhow::Result<()> {
        let (a, b) = (MessageId::new_uuid(), MessageId::new_uuid());
        assert_ne!(a, b);
        validate_slug(a.as_str())
    }

    #[test]
    fn id_schemas_are_plain_strings() -> anyhow::Result<()> {
        use utoipa::PartialSchema;

        let schema_of = |schema: utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>| {
            serde_json::to_value(schema).map_err(anyhow::Error::from)
        };
        // A transparent string newtype is a plain `string` in OpenAPI, not an
        // object wrapper around a value (a doc comment may add a description).
        let companion = schema_of(CompanionId::schema())?;
        assert_eq!(companion["type"], serde_json::json!("string"));
        assert!(companion.get("properties").is_none());
        let message = schema_of(MessageId::schema())?;
        assert_eq!(message["type"], serde_json::json!("string"));
        assert_eq!(message["format"], serde_json::json!("uuid"));
        assert!(message.get("properties").is_none());
        Ok(())
    }
}
