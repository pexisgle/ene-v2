//! What the host knows about a model before it calls it: the definition of one it
//! runs itself, and for the others the rows it ships with, under the ones it
//! downloaded from models.dev.

use crate::local::catalog::{Spec, Use};
use rig_core::{
    catalog::{Catalog, ModelSpec, ReasoningSupport},
    completion::Effort,
    providers::registry::ProviderId,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// What is known about a model before it is asked anything. The default is what
/// is assumed of one nobody describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    /// The context window it holds.
    pub(crate) window: Option<u32>,
    /// The most tokens one request may carry, when that is less than the window.
    pub(crate) input: Option<u32>,
    /// The most tokens one reply may take.
    pub(crate) output: Option<u32>,
    /// Whether it reads pictures.
    pub(crate) pictures: bool,
    /// How deep it may be told to reason.
    pub(crate) reasoning: ReasoningSupport,
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            window: None,
            input: None,
            output: None,
            pictures: false,
            // What a model that reasons takes, whoever provides it. One that does
            // not ignores being told.
            reasoning: ReasoningSupport::Listed {
                levels: vec![Effort::Low, Effort::Medium, Effort::High],
                budget: None,
                can_disable: false,
                default: None,
            },
        }
    }
}

impl From<&Spec> for Facts {
    fn from(spec: &Spec) -> Self {
        Self {
            window: Some(spec.context),
            pictures: spec.serves(Use::Vision),
            reasoning: ReasoningSupport::Listed {
                levels: Vec::new(),
                budget: None,
                can_disable: true,
                default: None,
            },
            ..Self::default()
        }
    }
}

impl From<&ModelSpec> for Facts {
    fn from(spec: &ModelSpec) -> Self {
        Self {
            window: spec.context_window.filter(|window| *window > 0),
            input: spec.max_input_tokens,
            output: spec.output_limit(),
            pictures: spec.input.image,
            reasoning: match &spec.reasoning {
                ReasoningSupport::Unknown { .. } => Self::default().reasoning,
                known => known.clone(),
            },
        }
    }
}

/// The public models the host knows, one row per provider that serves each.
pub(crate) struct ModelCatalog(parking_lot::RwLock<Catalog>);

impl Default for ModelCatalog {
    fn default() -> Self {
        Self(parking_lot::RwLock::new(Catalog::builtin().clone()))
    }
}

impl ModelCatalog {
    /// Keeps the host's catalog in step with models.dev until the host stops.
    pub(crate) async fn refresh(&self, http: &reqwest::Client, stop: CancellationToken) {
        let follow = async {
            loop {
                let wait = match download(http).await {
                    Ok(catalog) => {
                        self.hold(catalog);
                        Duration::from_hours(6)
                    }
                    Err(_) => Duration::from_mins(5),
                };
                tokio::time::sleep(wait).await;
            }
        };
        stop.run_until_cancelled(follow).await;
    }

    /// Replaces the rows with those of `catalog`.
    pub(crate) fn hold(&self, catalog: Catalog) {
        *self.0.write() = catalog;
    }

    /// What is known about `model` as `vendor` serves it.
    ///
    /// A connection no vendor maps, such as a gateway, serves models the catalog
    /// files under someone else, so there every row of the model speaks: the
    /// smallest window fits them all, and the model reads pictures when at least
    /// half of the rows say so, because a reseller can strip them.
    pub(crate) fn facts(&self, vendor: Option<&str>, model: &str) -> Facts {
        let catalog = self.0.read();
        let row = vendor
            .and_then(ProviderId::catalog)
            .and_then(|vendor| catalog.get(vendor, model));
        if let Some(row) = row {
            return row.spec.into();
        }
        let is_it = |row: &&ModelSpec| bare(&row.id).eq_ignore_ascii_case(bare(model));
        let rows: Vec<Facts> = catalog.iter().filter(is_it).map(Facts::from).collect();
        let least = |said: fn(&Facts) -> Option<u32>| rows.iter().filter_map(said).min();
        let reading = rows.iter().filter(|row| row.pictures).count();
        Facts {
            window: least(|row| row.window),
            input: least(|row| row.input),
            output: least(|row| row.output),
            pictures: reading > 0 && reading * 2 >= rows.len(),
            // How it reasons is told the way each vendor takes it, so no row
            // speaks for another's.
            ..Facts::default()
        }
    }
}

/// An id without the vendor a gateway prefixes it with.
fn bare(id: &str) -> &str {
    id.rsplit_once('/').map_or(id, |(_, name)| name)
}

/// The catalog models.dev serves today, laid over the host's own rows.
async fn download(http: &reqwest::Client) -> anyhow::Result<Catalog> {
    let response = http
        .get("https://models.dev/api.json")
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    let bytes = crate::net::bounded_body(response, 16 * 1024 * 1024).await?;
    let (fetched, _) = Catalog::from_models_dev(std::str::from_utf8(&bytes)?)?;
    anyhow::ensure!(fetched.iter().next().is_some(), "empty model catalog");
    Ok(Catalog::builtin().with_models_dev(&fetched))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in rows with `rows` laid over them.
    fn catalog(rows: impl IntoIterator<Item = ModelSpec>) -> ModelCatalog {
        let mut catalog = Catalog::builtin().clone();
        rows.into_iter().for_each(|row| catalog.insert(row));
        ModelCatalog(parking_lot::RwLock::new(catalog))
    }

    /// The row of `model` as `vendor` serves it. A vendor is declared, so that of
    /// a reseller this build has no preset for is filed like any other.
    fn row(vendor: &str, model: &str, window: u32, pictures: bool) -> ModelSpec {
        let vendor = ProviderId::declare(vendor).expect("a vendor");
        let mut row = ModelSpec::new(vendor, model).with_context_window(window);
        row.input.image = pictures;
        row
    }

    /// What a row says of its model's reasoning stands, and a row that does not
    /// say leaves what any model takes.
    #[test]
    fn a_row_says_how_deep_its_model_reasons() {
        for (said, known) in [
            (ReasoningSupport::None, ReasoningSupport::None),
            (
                ReasoningSupport::Unknown { default: None },
                Facts::default().reasoning,
            ),
        ] {
            let row = row("openai", "reasoner", 8_192, false).with_reasoning(said);
            let facts = catalog([row]).facts(Some("openai"), "reasoner");
            assert_eq!(facts.reasoning, known);
        }
    }

    /// A gateway's model is found by its id, with or without a vendor's prefix and
    /// in any case, and the smallest window of its rows fits them all.
    #[test]
    fn a_model_on_a_gateway_is_what_all_its_rows_say() {
        let catalog = catalog([
            row("openrouter", "deepseek/flash-1017", 163_840, false),
            row("together", "deepseek/flash-1017", 65_536, false),
            row("groq", "flash-1017", 131_072, false),
            row("deepseek", "someone/solo", 32_768, false),
        ]);
        for (model, window) in [
            ("deepseek/flash-1017", 65_536),
            ("flash-1017", 65_536),
            ("FLASH-1017", 65_536),
            ("solo", 32_768),
        ] {
            assert_eq!(catalog.facts(None, model).window, Some(window), "{model}");
        }
        assert_eq!(catalog.facts(None, "nobody/knows-this"), Facts::default());
    }

    /// One reseller that strips pictures does not decide for the model: it reads
    /// them when at least half of its rows say so.
    #[test]
    fn no_single_row_decides_whether_a_model_reads_pictures() {
        let vendors = ["openrouter", "together", "groq"];
        for (reading, answer) in [
            (&[true, true, false][..], true),
            (&[true, false], true),
            (&[true, false, false], false),
            (&[false], false),
        ] {
            let rows = vendors.iter().zip(reading);
            let rows = rows.map(|(vendor, reads)| row(vendor, "acme/model", 0, *reads));
            let facts = catalog(rows).facts(None, "model");
            assert_eq!(facts.pictures, answer, "{reading:?}");
        }
    }

    /// The vendor's own row speaks for a model on its own connection.
    #[test]
    fn a_vendors_row_answers_before_the_others_do() {
        let catalog = catalog([
            row("openai", "fixture", 128_000, true),
            row("openrouter", "openai/fixture", 64_000, false),
            row("together", "openai/fixture", 64_000, false),
        ]);
        let own = catalog.facts(Some("openai"), "fixture");
        assert_eq!((own.window, own.pictures), (Some(128_000), true));
        let gateway = catalog.facts(None, "fixture");
        assert_eq!((gateway.window, gateway.pictures), (Some(64_000), false));
    }

    /// The eye the host runs itself is given what it is there to see.
    #[test]
    fn a_model_of_the_hosts_own_is_what_its_definition_says() {
        for spec in crate::local::catalog::MODELS {
            let facts = Facts::from(spec);
            assert_eq!(facts.window, Some(spec.context));
            assert_eq!(facts.pictures, spec.serves(Use::Vision), "{spec:?}");
        }
    }
}
