//! The reasoning effort levels a model offers.
//!
//! The host validates a saved model selection against this answer and reports
//! it to the desktop, so both agree on what a model accepts without either of
//! them holding a table of its own. The fallback levels per adapter live with
//! the adapter, in the host.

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

/// The effort levels a model offers.
///
/// A model its catalog marks as not reasoning offers none, and the levels the
/// catalog lists come first: they are the model's own answer, which knows more
/// than the adapter's fallback. Everything else falls back to that table, and
/// an adapter without one offers the portable middle only when the catalog says
/// its model reasons.
pub fn levels(
    fallback: Option<&[Effort]>,
    reasoning_supported: Option<bool>,
    catalog_levels: Option<&[Effort]>,
) -> Vec<Effort> {
    if reasoning_supported == Some(false) {
        return Vec::new();
    }
    if let Some(levels) = catalog_levels.filter(|levels| !levels.is_empty()) {
        return levels.to_vec();
    }
    match fallback {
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

    /// The fallback levels the host's adapters spell out, as their tables give
    /// them; an adapter with no table answers from the catalog alone.
    const OPENAI: &[Effort] = &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High];
    const LOCAL: &[Effort] = &[Effort::Off];

    /// A model its catalog marks as not reasoning offers nothing, whatever its
    /// adapter's fallback says and whatever levels it lists.
    #[test]
    fn a_model_that_does_not_reason_offers_no_levels() {
        for fallback in [Some(OPENAI), Some(LOCAL), None] {
            assert_eq!(levels(fallback, Some(false), None), []);
            assert_eq!(
                levels(fallback, Some(false), Some(&[Effort::High])),
                [],
                "{fallback:?}"
            );
        }
    }

    /// The catalog's own levels are the model's answer, with the adapter's
    /// fallback used only when the catalog has none.
    #[test]
    fn the_catalogs_levels_come_first() {
        let listed = [Effort::Off, Effort::High];
        assert_eq!(levels(Some(OPENAI), Some(true), Some(&listed)), listed);
        assert_eq!(levels(Some(OPENAI), None, Some(&listed)), listed);
        // An empty list says nothing, so the adapter's fallback answers.
        assert_eq!(
            levels(Some(OPENAI), None, Some(&[])),
            [Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]
        );
    }

    /// An adapter's fallback answers whether or not the catalog says anything
    /// about the model.
    #[test]
    fn an_adapters_fallback_answers_without_a_catalog_row() {
        assert_eq!(
            levels(Some(OPENAI), None, None),
            [Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]
        );
        assert_eq!(
            levels(Some(OPENAI), Some(true), None),
            [Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]
        );
        // The host's own runtime accepts one level: its models reason or not.
        assert_eq!(levels(Some(LOCAL), None, None), [Effort::Off]);
        assert_eq!(levels(Some(LOCAL), Some(true), None), [Effort::Off]);
    }

    /// An adapter without a fallback offers the portable middle only when its
    /// catalog says the model reasons.
    #[test]
    fn an_adapter_without_a_fallback_needs_the_catalog_to_say_it_reasons() {
        assert_eq!(
            levels(None, Some(true), None),
            [Effort::Low, Effort::Medium, Effort::High]
        );
        assert_eq!(levels(None, None, None), []);
    }
}
