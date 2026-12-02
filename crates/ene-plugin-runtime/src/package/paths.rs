//! Portable package paths and identifiers.
use crate::Result;
use std::collections::BTreeMap;

/// Portable package paths use forward slashes, never native device paths.
pub(super) fn relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.contains([':', '<', '>', '"', '|', '?', '*'])
                && !part.ends_with(['.', ' '])
                && !reserved_device(part)
        })
}

fn reserved_device(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(suffix.as_bytes(), [b'1'..=b'9']) || matches!(suffix, "¹" | "²" | "³")
        })
}
pub(super) fn identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Registers every directory and file a package path names.
///
/// Two paths may share a directory only when they spell it identically, so a
/// package cannot rely on the host folding case or normalising separators. Each
/// prefix is checked as a borrowed slice of `path`; only the folded key of a new
/// component is allocated.
pub(super) fn portable_name(
    names: &mut BTreeMap<String, (String, bool)>,
    path: &str,
) -> Result<()> {
    if !relative(path) {
        return Err(anyhow::anyhow!("invalid_package"));
    }
    let mut start = 0;
    loop {
        let slash = path[start..].find('/').map(|offset| start + offset);
        let (prefix, directory) = match slash {
            Some(slash) => (&path[..slash], true),
            None => (path, false),
        };
        let key = prefix.to_lowercase();
        match names.get(key.as_str()) {
            Some((spelling, known_directory)) => {
                if !(directory && *known_directory && spelling == prefix) {
                    return Err(anyhow::anyhow!("invalid_package"));
                }
            }
            None => {
                names.insert(key, (prefix.to_owned(), directory));
            }
        }
        match slash {
            Some(slash) => start = slash + 1,
            None => return Ok(()),
        }
    }
}
