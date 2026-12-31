//! Privacy masking for stimulus text, and the blocked apps dropped before it
//! travels any further.
//!
//! Built-in rules redact the secret shapes that leak into screen observations and
//! node events (bearer tokens, common API key formats, `password=`-style
//! assignments and credit-card-like digit runs); the person's own
//! `masked_patterns` regexes add to them, and one that does not compile is logged
//! and skipped, never fatal.

use regex::Regex;

/// The replacement every rule writes over a secret.
const REDACTED: &str = "[REDACTED]";

/// The built-in rules, as `(pattern, replacement)`. A replacement may name capture
/// groups (`$1`) to keep a key name next to its redacted value.
///
/// The key-value rule opens with `(^|[^A-Za-z0-9_])` rather than `\b`, and keeps
/// that character in the replacement: Rust's `regex` reads a Japanese character as
/// a word character, so `パスワードにpassword=hunter2` has no `\b` before
/// `password`, while an ASCII boundary keeps `mypassword=` unmatched.
const BUILT_IN_RULES: &[(&str, &str)] = &[
    (r"(?i)bearer\s+[A-Za-z0-9._~+/\-]+={0,2}", REDACTED),
    (r"sk-[A-Za-z0-9_\-]{8,}", REDACTED),
    (r"gh[pousr]_[A-Za-z0-9]{20,}", REDACTED),
    (r"github_pat_[A-Za-z0-9_]{20,}", REDACTED),
    (r"\bAKIA[A-Z0-9]{16}\b", REDACTED),
    (
        r"(?i)(^|[^A-Za-z0-9_])(password|secret|token|api[_-]?key)(\s*[:=]\s*)\S+",
        "${1}${2}${3}[REDACTED]",
    ),
    (r"\b\d{4}[- ]?\d{4}[- ]?\d{4}[- ]?\d{4}\b", REDACTED),
];

/// What a blocked app name is compared as inside a text: a whole word, with the
/// same ASCII boundary the masking rules use, so a Japanese character next to the
/// name counts as a boundary and an ASCII word continuing into it does not.
const WORD_BOUNDARY: &str = r"(?i)(^|[^A-Za-z0-9_])";

/// The compiled masking rules and the blocked app names, built once from the
/// settings and reused for every stimulus.
pub(crate) struct Mask {
    rules: Vec<(Regex, String)>,
    /// The blocked names, normalized for an exact comparison with `app`.
    blocked: Vec<String>,
    /// The same names as whole-word matches, for a stimulus without `app`.
    mentions: Vec<Regex>,
}

impl Default for Mask {
    /// The built-in rules alone, with no user patterns and no blocked apps.
    fn default() -> Self {
        Self::new(&[], &[])
    }
}

impl Mask {
    /// Compiles the built-in rules, the person's `masked_patterns` and the
    /// whole-word forms of `blocked_apps`.
    pub(crate) fn new(masked_patterns: &[String], blocked_apps: &[String]) -> Self {
        let mut rules = built_in_rules();
        for pattern in masked_patterns {
            match Regex::new(pattern) {
                Ok(regex) => rules.push((regex, REDACTED.to_owned())),
                Err(error) => {
                    tracing::warn!(%error, %pattern, "skipping a masked_patterns regex that does not compile");
                }
            }
        }
        let blocked: Vec<String> = blocked_apps
            .iter()
            .map(|name| normalize(name))
            .filter(|name| !name.is_empty())
            .collect();
        let mentions = blocked.iter().filter_map(|name| mention(name)).collect();
        Self {
            rules,
            blocked,
            mentions,
        }
    }

    /// The text with every secret redacted, or `None` when nothing matched.
    pub(crate) fn mask_text(&self, text: &str) -> Option<String> {
        let mut masked = text.to_owned();
        for (regex, replacement) in &self.rules {
            masked = regex
                .replace_all(&masked, replacement.as_str())
                .into_owned();
        }
        (masked != text).then_some(masked)
    }

    /// Whether a blocked app is named by the `app` metadata or, when the stimulus
    /// carries none, by a whole word of the text.
    pub(crate) fn is_blocked(&self, app: Option<&str>, text: &str) -> bool {
        if self.blocked.is_empty() {
            return false;
        }
        match app.map(normalize).filter(|app| !app.is_empty()) {
            // The front window is the whole answer: nothing else in the text can
            // name another app than the one that is on screen.
            Some(app) => self.blocked.contains(&app),
            None => self.mentions.iter().any(|regex| regex.is_match(text)),
        }
    }
}

/// A blocked app name or an `app` metadata value, normalized for comparison:
/// trimmed, lowercased, and without the `.exe` a Windows name carries.
fn normalize(name: &str) -> String {
    let trimmed = name.trim().to_lowercase();
    match trimmed.strip_suffix(".exe") {
        Some(stem) => stem.trim_end().to_owned(),
        None => trimmed,
    }
}

/// One blocked app name as a whole-word match over a stimulus text. The escaped
/// name cannot break the pattern, so this only fails on a regex engine error.
fn mention(name: &str) -> Option<Regex> {
    Regex::new(&format!(
        "{WORD_BOUNDARY}{}([^A-Za-z0-9_]|$)",
        regex::escape(name)
    ))
    .ok()
}

/// Compiles the built-in rules.
fn built_in_rules() -> Vec<(Regex, String)> {
    BUILT_IN_RULES
        .iter()
        .filter_map(|(pattern, replacement)| {
            Some((Regex::new(pattern).ok()?, (*replacement).to_owned()))
        })
        .collect()
}
