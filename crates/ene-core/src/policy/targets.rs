use super::{COMMAND_KEYS, PATH_KEYS, RuleEffect, URL_KEYS};
use globset::{GlobBuilder, GlobMatcher};
use serde_json::{Map, Value};
use url::Url;

/// The kind of typed target a pattern is compared against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetKind {
    Path,
    Command,
    Url,
}

fn target_kind(key: &str) -> Option<TargetKind> {
    let key = key.trim().to_ascii_lowercase();
    if PATH_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Path)
    } else if COMMAND_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Command)
    } else if URL_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Url)
    } else {
        None
    }
}

/// Collects the typed targets a saved rule pattern is matched against.
fn collect_targets(key: Option<&str>, value: &Value, out: &mut Vec<(TargetKind, String)>) {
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
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            match kind {
                TargetKind::Path => out.push((kind, normalize_path(text))),
                TargetKind::Url => out.push((kind, text.to_owned())),
                TargetKind::Command => out.push((kind, text.to_owned())),
            }
        }
        _ => {}
    }
}

fn normalize_path(value: &str) -> String {
    value
        .replace('\\', "/")
        .split('/')
        .filter(|part| *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn glob_for(kind: TargetKind, pattern: &str) -> Option<GlobMatcher> {
    let (pattern, case_insensitive) = match kind {
        TargetKind::Path => (normalize_path(pattern), cfg!(windows)),
        TargetKind::Command => (pattern.to_owned(), cfg!(windows)),
        TargetKind::Url => (pattern.to_owned(), true),
    };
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
        .case_insensitive(case_insensitive)
        .backslash_escape(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
}

/// A scoped allow must cover every extracted target in the operation.
pub(super) fn pattern_matches(
    pattern: &str,
    arguments: &Map<String, Value>,
    mode: RuleEffect,
) -> bool {
    let pattern = pattern.trim();
    if pattern == "*" {
        return true;
    }
    let mut candidates = Vec::new();
    for (key, value) in arguments {
        collect_targets(Some(key), value, &mut candidates);
    }
    if candidates.is_empty() {
        return false;
    }
    let globs = [TargetKind::Path, TargetKind::Command, TargetKind::Url]
        .map(|kind| glob_for(kind, pattern));
    let matches = |(kind, value): &(TargetKind, String)| {
        let index = match kind {
            TargetKind::Path => 0,
            TargetKind::Command => 1,
            TargetKind::Url => 2,
        };
        globs[index].as_ref().is_some_and(|glob| {
            glob.is_match(value)
                || (*kind == TargetKind::Url
                    && Url::parse(value)
                        .ok()
                        .is_some_and(|url| url.host_str().is_some_and(|host| glob.is_match(host))))
        })
    };
    if mode == RuleEffect::Allow {
        candidates.iter().all(matches)
    } else {
        candidates.iter().any(matches)
    }
}
