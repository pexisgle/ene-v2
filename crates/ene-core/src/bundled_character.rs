//! A character shipped as files under `assets/characters/<folder>/character.toml`.
//!
//! The host seeds an empty state from these files, so the default character is
//! edited and distributed as data instead of being compiled in.

use crate::persona::Persona;
use anyhow::{Result, bail};
use serde::Deserialize;

/// The file name of a bundled character's definition inside its folder.
pub const MANIFEST: &str = "character.toml";

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundledCharacter {
    pub id: String,
    /// VRM path relative to the character's folder, written with `/`.
    pub avatar: String,
    #[serde(default)]
    pub companion: Option<BundledCompanion>,
    pub profile: Persona,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundledCompanion {
    pub name: String,
}

impl BundledCharacter {
    pub fn parse(text: &str) -> Result<Self> {
        // An editor on Windows may save CRLF, which would otherwise end up
        // inside multi-line prompt strings.
        let character: Self = toml::from_str(&text.replace("\r\n", "\n"))?;
        if character.id.is_empty()
            || !character
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("character id must be ASCII letters, digits, '-' or '_'");
        }
        if !relative_path(&character.avatar) {
            bail!("avatar must be a relative path inside the character folder");
        }
        if character.profile.name.trim().is_empty() {
            bail!("profile name is required");
        }
        Ok(character)
    }
}

/// Whether `path` names a file below its base folder on every platform: no
/// root, drive, empty, `.` or `..` segment.
pub fn relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(':')
        && path
            .split(['/', '\\'])
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
id = "sample"
avatar = "model.vrm"
[profile]
name = "サンプル"
persona = "p"
speech = "s"
"#;

    #[test]
    fn a_minimal_definition_parses_with_empty_lists() -> Result<()> {
        let character = BundledCharacter::parse(MINIMAL)?;
        assert_eq!(character.id, "sample");
        assert_eq!(character.companion, None);
        assert_eq!(character.profile.facets, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn unsafe_avatar_paths_and_ids_are_rejected() {
        for avatar in [
            "",
            "../x.vrm",
            "/x.vrm",
            "C:/x.vrm",
            "a//b.vrm",
            "a\\..\\b.vrm",
        ] {
            let text = MINIMAL.replace("model.vrm", &avatar.replace('\\', "\\\\"));
            assert!(BundledCharacter::parse(&text).is_err(), "{avatar}");
        }
        assert!(BundledCharacter::parse(&MINIMAL.replace("sample", "a/b")).is_err());
        assert!(BundledCharacter::parse(&MINIMAL.replace("persona", "unknown")).is_err());
    }

    #[test]
    fn the_shipped_default_character_parses() -> Result<()> {
        let text = include_str!("../../../assets/characters/ene/character.toml");
        let character = BundledCharacter::parse(text)?;
        assert_eq!(character.id, "ene");
        assert_eq!(character.avatar, "ENE.vrm");
        assert_eq!(character.profile.name, "エネ");
        assert_eq!(character.profile.examples.len(), 4);
        assert!(character.profile.examples[0].starts_with("ユーザー："));
        assert!(character.profile.examples[0].contains("\n本人："));
        Ok(())
    }
}
