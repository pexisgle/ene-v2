use super::{Action, COMMAND_KEYS, PATH_KEYS, RuleEffect, URL_KEYS, is_key};
use globset::{GlobBuilder, GlobMatcher};
use serde_json::Value;
use std::cell::OnceCell;
use url::{Host, Url};

/// The kind of typed target a pattern is compared against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetKind {
    Path,
    Command,
    Url,
}

fn target_kind(key: &str) -> Option<TargetKind> {
    let key = key.trim();
    if is_key(PATH_KEYS, key) {
        Some(TargetKind::Path)
    } else if is_key(COMMAND_KEYS, key) {
        Some(TargetKind::Command)
    } else if is_key(URL_KEYS, key) {
        Some(TargetKind::Url)
    } else {
        None
    }
}

/// Collects the typed targets a saved rule pattern is matched against.
fn collect_targets<'a>(key: Option<&str>, value: &'a Value, out: &mut Vec<(TargetKind, &'a str)>) {
    match value {
        Value::Object(entries) => {
            for (name, value) in entries {
                collect_targets(Some(name), value, out);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_targets(key, value, out);
            }
        }
        Value::String(text) => {
            let Some(kind) = key.and_then(target_kind) else {
                return;
            };
            if text.is_empty() {
                return;
            }
            out.push((kind, text));
        }
        _ => {}
    }
}

/// Collapses repeated separators and `.` segments so aliases of one path compare equal.
fn normalize_path(value: &str) -> String {
    let value = value.replace(std::path::MAIN_SEPARATOR, "/");
    let mut out = String::with_capacity(value.len());
    if value.starts_with('/') {
        out.push('/');
    }
    for part in value.split('/').filter(|part| !matches!(*part, "" | ".")) {
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

/// Collapses repeated separators and `.` segments of a path whose syntax belongs
/// to another receiver (an MCP server, a remote device). Only `/` separates
/// unless `backslash` also folds `\`, which restrictive rules use so a Windows
/// spelling of a denied path cannot slip past them.
fn remote_path(value: &str, backslash: bool) -> String {
    let value = if backslash {
        value.replace('\\', "/")
    } else {
        value.to_owned()
    };
    let mut out = String::with_capacity(value.len());
    if value.starts_with('/') {
        out.push('/');
    }
    for part in value.split('/').filter(|part| !matches!(*part, "" | ".")) {
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

/// Lexically resolves `..` in a path already normalized to `/` separators.
/// A `..` above a root is dropped; one above a relative start is kept.
fn resolve_dots(normalized: &str) -> String {
    let rooted = normalized.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized.split('/').filter(|part| !part.is_empty()) {
        if part != ".." {
            parts.push(part);
        } else if parts.last().is_some_and(|last| *last != "..") {
            parts.pop();
        } else if !rooted {
            parts.push(part);
        }
    }
    let joined = parts.join("/");
    if rooted { format!("/{joined}") } else { joined }
}

fn has_parent(normalized: &str) -> bool {
    normalized.split('/').any(|part| part == "..")
}

/// Matches a path that is not inside a workspace. An allow covers only the
/// normalized spelling and never a path that climbs with `..`; a deny or
/// confirm matches every alias of the path (raw, normalized, `..` resolved,
/// backslashes folded) so an equivalent spelling cannot avoid it.
fn matches_remote_path(pattern: &str, value: &str, mode: RuleEffect) -> bool {
    if mode == RuleEffect::Allow {
        let normalized = remote_path(value, false);
        return !has_parent(&normalized)
            && !has_parent(&remote_path(value, true))
            && text_matches(&remote_path(pattern, false), &normalized);
    }
    text_matches(pattern, value)
        || [false, true].into_iter().any(|backslash| {
            let pattern = remote_path(pattern, backslash);
            let normalized = remote_path(value, backslash);
            text_matches(&pattern, &normalized)
                || text_matches(&pattern, &resolve_dots(&normalized))
        })
}

// A command or URL component is text, including on Windows where a filesystem
// glob would treat backslashes as path separators. Only '*' is a wildcard.
fn text_matches(pattern: &str, value: &str) -> bool {
    let mut parts = pattern.split('*');
    let prefix = parts.next().unwrap_or_default();
    let Some(suffix) = parts.next_back() else {
        return value == prefix;
    };
    let Some(mut rest) = value
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
    else {
        return false;
    };
    for part in parts {
        let Some((_, tail)) = rest.split_once(part) else {
            return false;
        };
        rest = tail;
    }
    true
}

fn optional_matches(pattern: Option<&str>, value: Option<&str>, allow_extra: bool) -> bool {
    match pattern {
        Some(pattern) => value.is_some_and(|value| text_matches(pattern, value)),
        None => value.is_none() || allow_extra,
    }
}

fn url_matches(rule: &Url, value: &Url) -> bool {
    // A trailing star can still cover a query or fragment on a matching path.
    // Each explicitly scoped component must match its own part of the URL.
    rule.scheme() == value.scheme()
        && rule.port() == value.port()
        && text_matches(rule.username(), value.username())
        && optional_matches(rule.password(), value.password(), false)
        && optional_matches(
            rule.host_str().map(str::to_ascii_lowercase).as_deref(),
            value.host_str().map(str::to_ascii_lowercase).as_deref(),
            false,
        )
        && text_matches(rule.path(), value.path())
        && optional_matches(rule.query(), value.query(), rule.path().ends_with('*'))
        && optional_matches(
            rule.fragment(),
            value.fragment(),
            rule.query().unwrap_or(rule.path()).ends_with('*'),
        )
}

// url::Url requires a concrete scheme and numeric port. A wildcard in either
// field is matched against the destination before parsing the rest of the rule.
fn wildcard_authority(pattern: &str, value: &Url) -> Option<Url> {
    let (scheme, rest) = pattern.split_once("://")?;
    if !text_matches(&scheme.to_ascii_lowercase(), value.scheme()) {
        return None;
    }
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_port = authority.rsplit('@').next()?;
    if let Some((_, port)) = host_port.rsplit_once(':')
        && port.contains('*')
        && port.bytes().all(|b| b == b'*' || b.is_ascii_digit())
    {
        let actual = value.port_or_known_default()?.to_string();
        if !text_matches(port, &actual) {
            return None;
        }
        return Url::parse(&format!(
            "{}://{}{}{}",
            value.scheme(),
            &authority[..authority.len() - port.len()],
            actual,
            &rest[end..]
        ))
        .ok();
    }
    Url::parse(&format!("{}://{rest}", value.scheme())).ok()
}

fn matches_url(pattern: &str, text: &str, mode: RuleEffect) -> bool {
    // Historical rules may be arbitrary globs over the entire URL. An
    // ambiguous restriction remains effective; a scoped allow needs a host.
    let restrictive = |value: &str| {
        mode != RuleEffect::Allow
            && text_matches(&pattern.to_ascii_lowercase(), &value.to_ascii_lowercase())
    };
    let Ok(value) = Url::parse(text) else {
        return restrictive(text);
    };
    if let Some(rule) = Url::parse(pattern)
        .ok()
        .or_else(|| wildcard_authority(pattern, &value))
    {
        return url_matches(&rule, &value);
    }
    Host::parse(pattern)
        .ok()
        .zip(value.host_str())
        .is_some_and(|(rule, host)| text_matches(&rule.to_string(), &host.to_ascii_lowercase()))
        || restrictive(text)
        || restrictive(&value[url::Position::BeforePath..])
}

fn path_glob(pattern: &str) -> Option<GlobMatcher> {
    let pattern: String = pattern
        .chars()
        .flat_map(|ch| {
            let escape = matches!(ch, '[' | ']' | '{' | '}' | '?' | '\\');
            escape
                .then_some('\\')
                .into_iter()
                .chain(std::iter::once(ch))
        })
        .collect();
    GlobBuilder::new(&pattern)
        .backslash_escape(true)
        .literal_separator(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
}

/// A scoped allow must cover every extracted target in the operation.
pub(super) fn pattern_matches(pattern: &str, action: &Action, mode: RuleEffect) -> bool {
    let pattern = pattern.trim();
    if pattern == "*" {
        return true;
    }
    let mut candidates = Vec::new();
    for (key, value) in &action.arguments {
        collect_targets(Some(key), value, &mut candidates);
    }
    if candidates.is_empty() {
        return false;
    }
    let workspace = action.target.receiver.starts_with("workspace/");
    let path = OnceCell::new();
    let matches = |&(kind, value): &(TargetKind, &str)| match kind {
        TargetKind::Path if workspace => {
            let value = normalize_path(value);
            let Some(glob) = path
                .get_or_init(|| path_glob(&normalize_path(pattern)))
                .as_ref()
            else {
                return false;
            };
            if mode == RuleEffect::Allow {
                !has_parent(&value) && glob.is_match(&value)
            } else {
                glob.is_match(&value) || glob.is_match(resolve_dots(&value))
            }
        }
        TargetKind::Path => matches_remote_path(pattern, value, mode),
        TargetKind::Command => text_matches(pattern, value),
        TargetKind::Url => matches_url(pattern, value, mode),
    };
    if mode == RuleEffect::Allow {
        candidates.iter().all(matches)
    } else {
        candidates.iter().any(matches)
    }
}
