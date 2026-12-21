//! The reasoning effort levels a provider offers.
//!
//! The host validates a saved model selection against this answer and reports
//! it to the desktop, so both agree on what a provider accepts without either
//! of them holding a table of its own.

/// How much a model reasons before it answers, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Effort {
    /// No reasoning at all.
    Off,
    /// The least reasoning the model offers.
    Minimal,
    Low,
    Medium,
    High,
    /// Extra-high effort.
    XHigh,
    /// The most reasoning the model offers.
    Max,
}

/// The levels a provider offers when its catalog says nothing about a model.
///
/// `provider` is the adapter a connection is reached by, such as `"openai"` or
/// `"openai-compatible"`; a provider this table does not know offers the
/// portable middle only when its catalog says the model reasons at all.
fn table(provider: &str) -> Option<&'static [Effort]> {
    match provider {
        "openai" => Some(&[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]),
        "anthropic" => Some(&[
            Effort::Off,
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::Max,
        ]),
        "gemini" => Some(&[Effort::Off, Effort::Low, Effort::Medium, Effort::High]),
        "openrouter" | "openai-compatible" | "sakura" | "raw" => {
            Some(&[Effort::Low, Effort::Medium, Effort::High])
        }
        "local" => Some(&[Effort::Off]),
        _ => None,
    }
}

/// The effort levels `provider` offers a model.
///
/// A model its catalog marks as not reasoning offers none, and the levels the
/// catalog lists come first: they are the model's own answer, which knows more
/// than the provider's table. Everything else falls back to that table, and a
/// provider without one offers the portable middle only when the catalog says
/// its model reasons.
pub fn levels(
    provider: &str,
    reasoning_supported: Option<bool>,
    catalog_levels: Option<&[Effort]>,
) -> Vec<Effort> {
    if reasoning_supported == Some(false) {
        return Vec::new();
    }
    if let Some(levels) = catalog_levels.filter(|levels| !levels.is_empty()) {
        return levels.to_vec();
    }
    match table(provider) {
        Some(levels) => levels.to_vec(),
        None if reasoning_supported == Some(true) => {
            vec![Effort::Low, Effort::Medium, Effort::High]
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model its catalog marks as not reasoning offers nothing, whatever its
    /// provider's table says and whatever levels it lists.
    #[test]
    fn a_model_that_does_not_reason_offers_no_levels() {
        for provider in ["openai", "anthropic", "local", "plugin", "unknown"] {
            assert_eq!(levels(provider, Some(false), None), [], "{provider}");
            assert_eq!(
                levels(provider, Some(false), Some(&[Effort::High])),
                [],
                "{provider}"
            );
        }
    }

    /// The catalog's own levels are the model's answer, with the provider's
    /// table used only when the catalog has none.
    #[test]
    fn the_catalogs_levels_come_first() {
        let listed = [Effort::Off, Effort::High];
        assert_eq!(levels("openai", Some(true), Some(&listed)), listed);
        assert_eq!(levels("openai", None, Some(&listed)), listed);
        // An empty list says nothing, so the provider's table answers.
        assert_eq!(
            levels("openai", None, Some(&[])),
            [Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]
        );
    }

    /// Every provider in the table offers the levels it spells out, whether or
    /// not the catalog says anything about the model.
    #[test]
    fn each_provider_offers_its_table() {
        let cases: [(&str, &[Effort]); 7] = [
            (
                "openai",
                &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High],
            ),
            (
                "anthropic",
                &[
                    Effort::Off,
                    Effort::Low,
                    Effort::Medium,
                    Effort::High,
                    Effort::Max,
                ],
            ),
            (
                "gemini",
                &[Effort::Off, Effort::Low, Effort::Medium, Effort::High],
            ),
            ("openrouter", &[Effort::Low, Effort::Medium, Effort::High]),
            (
                "openai-compatible",
                &[Effort::Low, Effort::Medium, Effort::High],
            ),
            ("sakura", &[Effort::Low, Effort::Medium, Effort::High]),
            ("raw", &[Effort::Low, Effort::Medium, Effort::High]),
        ];
        for (provider, expected) in cases {
            assert_eq!(levels(provider, None, None), expected, "{provider}");
            assert_eq!(levels(provider, Some(true), None), expected, "{provider}");
        }
        // The host's own runtime accepts one level: its models reason or not.
        assert_eq!(levels("local", None, None), [Effort::Off]);
        assert_eq!(levels("local", Some(true), None), [Effort::Off]);
    }

    /// A provider without a table offers the portable middle only when its
    /// catalog says the model reasons.
    #[test]
    fn an_unknown_provider_needs_the_catalog_to_say_it_reasons() {
        for provider in ["plugin", "assembly", ""] {
            assert_eq!(
                levels(provider, Some(true), None),
                [Effort::Low, Effort::Medium, Effort::High],
                "{provider}"
            );
            assert_eq!(levels(provider, None, None), [], "{provider}");
        }
    }
}
