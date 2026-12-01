use super::FILE_LIMIT;
use anyhow::{Context as _, Result, bail};
use globset::{GlobBuilder, GlobMatcher};
use schemars::JsonSchema;
use serde::Deserialize;
use std::path::{Component, Path};

pub(super) fn relative(path: &str) -> Result<&Path> {
    let parsed = Path::new(path);
    if path.is_empty()
        || (cfg!(windows) && path.contains(':'))
        || parsed
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!("path must stay relative to the workspace");
    }
    Ok(parsed)
}

pub(super) fn text(bytes: &[u8]) -> Result<&str> {
    if bytes.contains(&0) {
        bail!("file is binary");
    }
    std::str::from_utf8(bytes).context("file is not UTF-8")
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Edit {
    #[schemars(length(min = 1))]
    old_text: String,
    new_text: String,
}

pub(super) fn edit(content: &str, edits: &[Edit]) -> Result<String> {
    if edits.is_empty() {
        bail!("edits must be a nonempty array");
    }
    let mut content = content.to_owned();
    for Edit {
        old_text: old,
        new_text: new,
    } in edits
    {
        let Some(first_char) = old.chars().next() else {
            bail!("oldText must not be empty");
        };
        let Some(index) = content.find(old) else {
            bail!("oldText did not match the file");
        };
        let end = index + old.len();
        // Check overlapping occurrences as well.
        let next = index + first_char.len_utf8();
        if content[next..].contains(old) {
            bail!("oldText matched more than once");
        }
        if content.len() - old.len() + new.len() > FILE_LIMIT {
            bail!("file exceeds the 4 MiB limit");
        }
        content.replace_range(index..end, new);
    }
    Ok(content)
}

pub(super) fn glob(pattern: &str) -> Result<(GlobMatcher, bool)> {
    Ok((
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()?
            .compile_matcher(),
        pattern.contains('/'),
    ))
}
