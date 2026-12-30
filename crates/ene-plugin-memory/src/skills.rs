//! The `SKILL.md` documents, split by who wrote them.
//!
//! A companion's own procedure notes live in `<data_dir>/skills/<name>/SKILL.md`
//! and are conversation data: a history erase takes them. A skill the person
//! saved from the settings screen lives in
//! `<data_dir>/settings/skills/<name>/SKILL.md` and survives every erase, next
//! to the other settings-like data.
//!
//! Both are plain Markdown with a short YAML frontmatter (`description`, and the
//! optional `context` the skill was learned in), so a person can read and edit
//! them in any editor. Listing and reading merge the two directories with
//! `settings/skills/` winning a name collision, since that one is the person's.
//!
//! The files are small, so they are written with `std::fs` from the hook that
//! needs them: no file IO of this plugin outlives the call that asked for it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use ene_domain::id::validate_slug;
use ene_plugin_abi::actions::{SkillDocument, SkillSaveRequest, SkillSummary};
use ene_plugin_abi::host::HostContext;

use crate::storage::normalize_scope;

/// The file one skill directory holds.
const SKILL_FILE_NAME: &str = "SKILL.md";

/// Which of the two skill directories a document belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Root {
    /// Written by a companion while it worked: taken by a history erase.
    Conversation,
    /// Written from the settings screen: kept through every erase.
    Settings,
}

/// The directory of one root.
fn root_dir(data_dir: &Path, root: Root) -> PathBuf {
    match root {
        Root::Conversation => data_dir.join("skills"),
        Root::Settings => data_dir.join("settings").join("skills"),
    }
}

/// The file one skill of `root` is stored in.
fn document_path(data_dir: &Path, root: Root, name: &str) -> PathBuf {
    root_dir(data_dir, root).join(name).join(SKILL_FILE_NAME)
}

/// The skill name, checked so it can never name a path outside the directory.
pub(crate) fn validated_name(name: &str) -> Result<String> {
    let name = name.trim();
    validate_slug(name).with_context(|| format!("skill name `{name}` cannot be a folder name"))?;
    Ok(name.to_owned())
}

/// Writes one document, replacing whatever the name held.
pub(crate) fn save(
    data_dir: &Path,
    root: Root,
    request: &SkillSaveRequest,
) -> Result<SkillDocument> {
    let name = validated_name(&request.name)?;
    // A work context is a workspace path or a node id, written on one line of the
    // frontmatter so it can never break it.
    let context = request
        .context
        .as_deref()
        .map(one_line)
        .filter(|text| !text.is_empty());
    let description = request.description.as_deref().map(one_line);
    let frontmatter = render(description.as_deref(), context.as_deref(), &request.body);
    let path = document_path(data_dir, root, &name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating the skill folder {}", parent.display()))?;
    }
    std::fs::write(&path, frontmatter)
        .with_context(|| format!("writing the skill {}", path.display()))?;
    let body = request.body.trim().to_owned();
    Ok(SkillDocument {
        name,
        description,
        context,
        body,
        updated_at: modified_at(&path),
    })
}

/// Reads one document from one root, when it is there.
pub(crate) fn read_from(data_dir: &Path, root: Root, name: &str) -> Result<Option<SkillDocument>> {
    let name = validated_name(name)?;
    let path = document_path(data_dir, root, &name);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let (description, context, body) = split(&raw);
    Ok(Some(SkillDocument {
        name,
        description,
        context,
        body,
        updated_at: modified_at(&path),
    }))
}

/// Reads one document, preferring the person's own copy.
pub(crate) fn read(data_dir: &Path, name: &str) -> Result<Option<SkillDocument>> {
    for root in [Root::Settings, Root::Conversation] {
        if let Some(document) = read_from(data_dir, root, name)? {
            return Ok(Some(document));
        }
    }
    Ok(None)
}

/// Every document of both roots, the person's copy winning a name collision.
pub(crate) fn list(data_dir: &Path) -> Result<Vec<SkillSummary>> {
    let mut merged: BTreeMap<String, SkillSummary> = BTreeMap::new();
    for root in [Root::Conversation, Root::Settings] {
        for summary in list_root(data_dir, root)? {
            merged.insert(summary.name.clone(), summary);
        }
    }
    Ok(merged.into_values().collect())
}

/// Every document of one root.
fn list_root(data_dir: &Path, root: Root) -> Result<Vec<SkillSummary>> {
    let dir = root_dir(data_dir, root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut summaries = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("listing {}", dir.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validated_name(&name).is_err() {
            continue;
        }
        let path = entry.path().join(SKILL_FILE_NAME);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let (description, context, _) = split(&raw);
        summaries.push(SkillSummary {
            name,
            description: description.unwrap_or_default(),
            context,
            updated_at: modified_at(&path),
        });
    }
    Ok(summaries)
}

/// The documents list, as the work session's one-line summaries read.
pub(crate) fn summaries_of(context: &Arc<dyn HostContext>) -> Result<Vec<SkillSummary>> {
    match context.data_dir() {
        Some(dir) => list(dir),
        None => Ok(Vec::new()),
    }
}

/// The summaries one work session is shown: the global documents, and the ones
/// bound to a scope this session acts on. That is the two tiers of
/// [mind](docs/design/mind.md) 3-1, and a skill learned elsewhere is left out
/// rather than shown as if it applied here.
pub(crate) fn summaries_for(
    context: &Arc<dyn HostContext>,
    scopes: &[String],
) -> Result<Vec<SkillSummary>> {
    let scopes: Vec<String> = scopes.iter().map(|scope| normalize_scope(scope)).collect();
    let skills = summaries_of(context)?;
    Ok(skills
        .into_iter()
        .filter(|skill| match &skill.context {
            None => true,
            Some(bound) => {
                let bound = normalize_scope(bound);
                scopes.iter().any(|scope| scope == &bound)
            }
        })
        .collect())
}

/// Removes one document from both roots, whether or not it was there.
pub(crate) fn delete(data_dir: &Path, name: &str) -> Result<()> {
    let name = validated_name(name)?;
    for root in [Root::Settings, Root::Conversation] {
        remove_document(data_dir, root, &name)?;
    }
    Ok(())
}

/// Removes one document from one root, whether or not it was there.
///
/// The hands' tool uses this with [`Root::Conversation`] alone: the person's own
/// `settings/skills/` is deleted from the settings screen, never by a companion.
pub(crate) fn delete_from(data_dir: &Path, root: Root, name: &str) -> Result<()> {
    let name = validated_name(name)?;
    remove_document(data_dir, root, &name)
}

/// Removes one document from one root, pruning the folder it leaves empty.
fn remove_document(data_dir: &Path, root: Root, name: &str) -> Result<()> {
    let path = document_path(data_dir, root, name);
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("removing the skill {}", path.display()))?;
    }
    if let Some(folder) = path.parent()
        && folder.exists()
    {
        let empty = folder
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none());
        if empty {
            std::fs::remove_dir(folder)
                .with_context(|| format!("removing the skill folder {}", folder.display()))?;
        }
    }
    Ok(())
}

/// Removes the skills companions learned, keeping the person's own.
pub(crate) fn erase_conversation_skills(data_dir: Option<&Path>) -> Result<()> {
    let Some(data_dir) = data_dir else {
        return Ok(());
    };
    remove_tree(&root_dir(data_dir, Root::Conversation))
}

/// Removes every skill, learned or saved.
pub(crate) fn erase_every_skill(data_dir: Option<&Path>) -> Result<()> {
    let Some(data_dir) = data_dir else {
        return Ok(());
    };
    remove_tree(&root_dir(data_dir, Root::Conversation))?;
    remove_tree(&root_dir(data_dir, Root::Settings))
}

/// Removes one directory tree, when it is there.
fn remove_tree(dir: &Path) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)
            .with_context(|| format!("removing the skills in {}", dir.display()))?;
    }
    Ok(())
}

/// The document one file holds: its frontmatter fields and its body.
fn split(raw: &str) -> (Option<String>, Option<String>, String) {
    let Some((frontmatter, body)) = split_frontmatter(raw) else {
        return (None, None, raw.trim().to_owned());
    };
    let mut description = None;
    let mut context = None;
    for line in frontmatter.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = field(value);
        match key.trim() {
            "description" => description = value,
            "context" => context = value,
            _ => {}
        }
    }
    (description, context, body.trim().to_owned())
}

/// The frontmatter and body of a `SKILL.md`, when it opens with a fenced
/// header.
///
/// An empty header (`---\n---\n<body>`, from a skill with no description and no
/// context) closes immediately: reading it as a body instead would carry the two
/// fences into every later `patch`, and they would pile up on each save.
fn split_frontmatter(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let rest = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))?;
    if let Some(body) = empty_frontmatter_body(rest) {
        return Some(("", body));
    }
    let end = rest.find("\n---")?;
    let (frontmatter, closing) = rest.split_at(end);
    let body = closing
        .strip_prefix("\n---")
        .unwrap_or(closing)
        .trim_start_matches(['\r', '\n']);
    Some((frontmatter, body))
}

/// The body of a document whose frontmatter block is empty, when it closes right
/// where it opened.
fn empty_frontmatter_body(rest: &str) -> Option<&str> {
    let closing = rest.strip_prefix("---")?;
    if closing.is_empty() {
        return Some("");
    }
    closing
        .strip_prefix("\r\n")
        .or_else(|| closing.strip_prefix('\n'))
}

/// One frontmatter value: trimmed, with surrounding quotes taken off.
fn field(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let unquoted = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(value);
    Some(unquoted.trim().to_owned())
}

/// One `SKILL.md`: a short frontmatter over the procedure body.
///
/// A document with neither a description nor a context is written as the body
/// alone: an empty `---\n---\n` header would only be another fence to keep in
/// step on every later `patch`.
fn render(description: Option<&str>, context: Option<&str>, body: &str) -> String {
    let description = description.filter(|text| !text.is_empty());
    let context = context.map(str::trim).filter(|text| !text.is_empty());
    if description.is_none() && context.is_none() {
        return format!("{}\n", body.trim());
    }
    let mut document = String::from("---\n");
    if let Some(description) = description {
        document.push_str("description: ");
        document.push_str(description);
        document.push('\n');
    }
    if let Some(context) = context {
        document.push_str("context: ");
        document.push_str(context);
        document.push('\n');
    }
    document.push_str("---\n\n");
    document.push_str(body.trim());
    document.push('\n');
    document
}

/// `text` on one line, so a description can never break the frontmatter.
fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// When one file was last written, as the host's ISO 8601 timestamps read.
fn modified_at(path: &Path) -> String {
    let Ok(modified) = std::fs::metadata(path).and_then(|metadata| metadata.modified()) else {
        return String::new();
    };
    jiff::Timestamp::try_from(modified).map_or_else(|_| String::new(), |stamp| stamp.to_string())
}
