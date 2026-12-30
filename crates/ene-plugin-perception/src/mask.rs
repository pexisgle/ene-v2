//! Privacy masking for stimulus text before it travels any further.
//!
//! Built-in rules redact the secret shapes that most often leak into screen
//! observations and node events (bearer tokens, common API key formats,
//! `password=`-style assignments and credit-card-like digit runs), and the
//! person's own `masked_patterns` regexes add to them. A user regex that does
//! not compile is logged and skipped, never fatal. `blocked_apps` names apps
//! whose observations are dropped outright by the caller.
//!
//! A blocked app is compared against the `app` metadata alone whenever the
//! client sends one, because that is the front window and nothing else. Only a
//! stimulus without `app` is searched for the name, and then as a whole word: a
//! blocked `LINE` must not silence a `deadline`, while `LINEを開いた` still
//! names it.

use regex::Regex;

/// The replacement every rule writes over a secret.
const REDACTED: &str = "[REDACTED]";

/// The built-in rules, as `(pattern, replacement)` pairs. The replacement may
/// name capture groups (`$1`) to keep a key name next to its redacted value.
///
/// The key-value rule opens with `(^|[^A-Za-z0-9_])` rather than `\b`, and keeps
/// that character in the replacement: Rust's `regex` reads a Japanese character
/// as a word character, so `パスワードにpassword=hunter2` has no `\b` before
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

/// What a blocked app name is compared as, inside the text: a whole word, with
/// the same ASCII boundary the masking rules use, so a Japanese character next
/// to the name counts as a boundary and an ASCII word continuing into it does
/// not.
const WORD_BOUNDARY: &str = r"(?i)(^|[^A-Za-z0-9_])";

/// The compiled masking rules plus the blocked app names, built once from the
/// plugin settings and reused for every stimulus.
#[derive(Clone, Debug)]
pub struct PrivacyMask {
    rules: Vec<(Regex, String)>,
    /// The blocked names, normalized for an exact comparison with `app`.
    blocked_apps: Vec<String>,
    /// The same names as whole-word matches, for a stimulus with no `app`.
    blocked_mentions: Vec<Regex>,
}

impl Default for PrivacyMask {
    /// The built-in rules alone, with no user patterns and no blocked apps.
    fn default() -> Self {
        Self::new(&[], &[])
    }
}

impl PrivacyMask {
    /// Compiles the built-in rules, the person's `masked_patterns` and the
    /// whole-word forms of `blocked_apps`.
    ///
    /// A user pattern that does not compile is logged and skipped so one typo
    /// cannot take the watch offline. Blocked app names are trimmed, lowercased
    /// and blank ones ignored.
    pub fn new(masked_patterns: &[String], blocked_apps: &[String]) -> Self {
        let mut rules = built_in_rules();
        for pattern in masked_patterns {
            match Regex::new(pattern) {
                Ok(regex) => rules.push((regex, REDACTED.to_owned())),
                Err(error) => {
                    tracing::warn!(%error, %pattern, "skipping a masked_patterns regex that does not compile");
                }
            }
        }
        let blocked_apps: Vec<String> = blocked_apps
            .iter()
            .map(|name| normalize_app_name(name))
            .filter(|name| !name.is_empty())
            .collect();
        let blocked_mentions = blocked_apps
            .iter()
            .filter_map(|name| match mention_regex(name) {
                Ok(regex) => Some(regex),
                Err(error) => {
                    tracing::warn!(%error, %name, "skipping a blocked_apps name that does not compile");
                    None
                }
            })
            .collect();
        Self {
            rules,
            blocked_apps,
            blocked_mentions,
        }
    }

    /// The text with every secret redacted, or `None` when nothing matched.
    pub fn mask_text(&self, text: &str) -> Option<String> {
        let mut masked = text.to_owned();
        for (regex, replacement) in &self.rules {
            masked = regex
                .replace_all(&masked, replacement.as_str())
                .into_owned();
        }
        (masked != text).then_some(masked)
    }

    /// Whether a blocked app is named by the `app` metadata or, when the
    /// stimulus carries none, by a whole word of the text.
    pub fn is_blocked_app(&self, app: Option<&str>, text: &str) -> bool {
        if self.blocked_apps.is_empty() {
            return false;
        }
        match app.map(normalize_app_name).filter(|app| !app.is_empty()) {
            // The front window is the whole answer: nothing else in the text
            // can name another app than the one that is on screen.
            Some(app) => self.blocked_apps.contains(&app),
            None => self
                .blocked_mentions
                .iter()
                .any(|regex| regex.is_match(text)),
        }
    }
}

/// A blocked app name or an `app` metadata value, normalized for comparison:
/// trimmed, lowercased, and without the `.exe` a Windows name carries.
fn normalize_app_name(name: &str) -> String {
    let trimmed = name.trim().to_lowercase();
    match trimmed.strip_suffix(".exe") {
        Some(stem) => stem.trim_end().to_owned(),
        None => trimmed,
    }
}

/// One blocked app name as a whole-word match over a stimulus text.
fn mention_regex(name: &str) -> Result<Regex, regex::Error> {
    Regex::new(&format!(
        "{WORD_BOUNDARY}{}([^A-Za-z0-9_]|$)",
        regex::escape(name)
    ))
}

/// Compiles the built-in rules; a rule that failed to compile is logged and
/// skipped (a unit test asserts this never happens for the shipped patterns).
fn built_in_rules() -> Vec<(Regex, String)> {
    BUILT_IN_RULES
        .iter()
        .filter_map(|(pattern, replacement)| match Regex::new(pattern) {
            Ok(regex) => Some((regex, (*replacement).to_owned())),
            Err(error) => {
                tracing::warn!(%error, %pattern, "a built-in mask rule did not compile");
                None
            }
        })
        .collect()
}
