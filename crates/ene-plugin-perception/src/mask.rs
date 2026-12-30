//! Privacy masking for stimulus text before it travels any further.
//!
//! Built-in rules redact the secret shapes that most often leak into screen
//! observations and node events (bearer tokens, common API key formats,
//! `password=`-style assignments and credit-card-like digit runs), and the
//! person's own `masked_patterns` regexes add to them. A user regex that does
//! not compile is logged and skipped, never fatal. `blocked_apps` names apps
//! whose observations are dropped outright by the caller.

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

/// The compiled masking rules plus the blocked app names, built once from the
/// plugin settings and reused for every stimulus.
#[derive(Clone, Debug)]
pub struct PrivacyMask {
    rules: Vec<(Regex, String)>,
    blocked_apps: Vec<String>,
}

impl Default for PrivacyMask {
    /// The built-in rules alone, with no user patterns and no blocked apps.
    fn default() -> Self {
        Self::new(&[], &[])
    }
}

impl PrivacyMask {
    /// Compiles the built-in rules and the person's `masked_patterns`.
    ///
    /// A user pattern that does not compile is logged and skipped so one typo
    /// cannot take the watch offline. Blocked app names are lowercased and
    /// blank ones ignored.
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
        let blocked_apps = blocked_apps
            .iter()
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        Self {
            rules,
            blocked_apps,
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

    /// Whether a blocked app is named by the `app` metadata or the text.
    pub fn is_blocked_app(&self, app: Option<&str>, text: &str) -> bool {
        if self.blocked_apps.is_empty() {
            return false;
        }
        let haystack = text.to_lowercase();
        self.blocked_apps.iter().any(|name| {
            app.is_some_and(|app| app.eq_ignore_ascii_case(name))
                || haystack.contains(name.as_str())
        })
    }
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
