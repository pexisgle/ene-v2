use ene_core::reasoning::Effort;
use ene_rpc::{Connection, ReasoningEffort};
use rig_core::{
    catalog::{Catalog, ModelSpec},
    completion,
    providers::registry::ProviderId,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// What the host knows about one model before it calls it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModelMetadata {
    pub(crate) context_window: u32,
    /// Where [`Self::context_window`] came from.
    pub(crate) context_source: super::context::Source,
    pub(crate) max_output_tokens: u32,
    pub(crate) image_input: bool,
    pub(crate) embedding_dimensions: u32,
    /// Whether the model reasons; `None` when the catalog does not know it.
    pub(crate) reasoning_supported: Option<bool>,
}

#[derive(Clone, Default)]
pub(crate) struct ModelCatalog(Arc<parking_lot::RwLock<Option<Catalog>>>);

impl ModelCatalog {
    pub(crate) async fn refresh(&self, http: reqwest::Client, cancel: CancellationToken) {
        loop {
            let wait = tokio::select! {
                () = cancel.cancelled() => return,
                catalog = download(&http) => match catalog {
                    Ok(catalog) => {
                        *self.0.write() = Some(catalog);
                        Duration::from_secs(21_600)
                    }
                    Err(_) => Duration::from_secs(300),
                },
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    pub(super) fn spec(&self, connection: &Connection, model: &str) -> Option<Arc<ModelSpec>> {
        let vendor = vendor(connection)?;
        let provider = ProviderId::catalog(vendor)?;
        let fetched = self.0.read();
        let builtin = Catalog::builtin().get(provider, model);
        let remote = fetched
            .as_ref()
            .and_then(|catalog| catalog.get(provider, model));
        remote.or(builtin).map(|result| result.shared())
    }

    pub(crate) fn context(&self, connection: &Connection, model: &str) -> Option<u32> {
        self.spec(connection, model)
            .and_then(|spec| spec.input_limit())
    }

    /// The context window the catalog's row for `model` names, when a vendor
    /// maps the connection at all.
    pub(crate) fn context_window(&self, connection: &Connection, model: &str) -> Option<u32> {
        self.spec(connection, model)
            .and_then(|spec| spec.context_window)
            .filter(|window| *window > 0)
    }

    /// What the catalog knows about its model ids across every provider it
    /// lists, for a model no vendor can be asked about by name.
    pub(crate) fn index(&self) -> ModelIndex {
        let fetched = self.0.read();
        ModelIndex::of(fetched.as_ref().unwrap_or_else(|| Catalog::builtin()))
    }

    /// Holds `catalog` as what the host downloaded, so a test reads the rows it
    /// names instead of whatever models.dev serves.
    #[cfg(test)]
    pub(crate) fn hold(&self, catalog: Catalog) {
        *self.0.write() = Some(catalog);
    }

    /// What the catalog knows about one model, with the answer the person gave
    /// about pictures applied.
    pub(crate) fn metadata(
        &self,
        connection: &Connection,
        model: &str,
        manual: Option<bool>,
        known: &ModelIndex,
    ) -> ModelMetadata {
        let mut result = ModelMetadata::default();
        let spec = self.spec(connection, model);
        if let Some(spec) = &spec {
            result.context_window = spec.context_window.unwrap_or_default();
            result.max_output_tokens = spec.max_output_tokens.unwrap_or_default();
            result.reasoning_supported = Some(spec.reasoning.supported());
        }
        // Pictures are settled in one order: the person's answer, which wins
        // either way, then the row of the connection's vendor, then what the
        // model id alone is known to read, and otherwise it reads none.
        result.image_input = manual
            .or(spec.map(|spec| spec.input.image))
            .or(known.images(model))
            .unwrap_or(false);
        result
    }

    /// The window a dialogue turn's history is fitted to before its prompt is
    /// sent, decided without asking the connection's server anything: the
    /// person's number, the catalog's row for the vendor, what the model id is
    /// known to hold elsewhere, then the default small enough to be safe.
    pub(crate) fn history_window(
        &self,
        connection: &Connection,
        model: &str,
        manual: Option<u32>,
    ) -> u32 {
        manual
            .or_else(|| self.context_window(connection, model))
            .or_else(|| self.index().window(model))
            .unwrap_or(super::context::DEFAULT_CONTEXT_WINDOW)
    }

    /// The reasoning effort levels `model` accepts on `connection`.
    ///
    /// A model the catalog does not list is answered from its adapter's
    /// fallback levels, so a selection is never refused for a model the host
    /// cannot look up.
    pub(crate) fn reasoning_levels(
        &self,
        connection: &Connection,
        model: &str,
    ) -> Vec<ReasoningEffort> {
        let spec = self.spec(connection, model);
        let supported = spec.as_ref().map(|spec| spec.reasoning.supported());
        let listed = spec.as_ref().and_then(|spec| {
            let mut levels: Vec<Effort> = spec
                .reasoning
                .levels()?
                .iter()
                .filter_map(|effort| effort_of(*effort))
                .collect();
            // rig's catalog efforts never name Off, so a model it says can turn
            // its reasoning off offers Off below the levels it lists.
            if spec.reasoning.can_disable() == Some(true) {
                levels.insert(0, Effort::Off);
            }
            Some(levels)
        });
        let fallback = super::adapters::Adapter::parse(&connection.adapter)
            .and_then(super::adapters::Adapter::fallback_levels);
        ene_core::reasoning::levels(fallback, supported, listed.as_deref())
            .into_iter()
            .map(effort_rpc)
            .collect()
    }
}

/// The portable effort one of rig's catalog efforts names.
fn effort_of(effort: completion::Effort) -> Option<Effort> {
    match effort {
        completion::Effort::Minimal => Some(Effort::Minimal),
        completion::Effort::Low => Some(Effort::Low),
        completion::Effort::Medium => Some(Effort::Medium),
        completion::Effort::High => Some(Effort::High),
        completion::Effort::XHigh => Some(Effort::XHigh),
        completion::Effort::Max => Some(Effort::Max),
        _ => None,
    }
}

/// The contract's effort for one the host reasons about.
fn effort_rpc(effort: Effort) -> ReasoningEffort {
    match effort {
        Effort::Off => ReasoningEffort::Off,
        Effort::Minimal => ReasoningEffort::Minimal,
        Effort::Low => ReasoningEffort::Low,
        Effort::Medium => ReasoningEffort::Medium,
        Effort::High => ReasoningEffort::High,
        Effort::XHigh => ReasoningEffort::Xhigh,
        Effort::Max => ReasoningEffort::Max,
    }
}

/// What the catalog knows about its model ids, gathered across every provider
/// it lists.
///
/// A gateway serves model ids the catalog files under someone else's vendor, so
/// a model reached on one is looked up by id alone: the id without a `vendor/`
/// prefix, in any case, and every row of that model votes whichever prefix its
/// provider writes. Several providers may list the same id with different
/// windows; the smallest is taken, because a prompt sized for the smaller one
/// still fits the larger. They may also disagree on pictures, because a
/// reseller can strip them; the id is taken to read them when at least half of
/// its rows say so, so that no single row decides.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModelIndex {
    /// What every id without its `vendor/` prefix is known to be.
    bare: HashMap<String, Known>,
}

/// What the rows of the catalog say about one id.
#[derive(Clone, Copy, Debug, Default)]
struct Known {
    /// The smallest window a row names, when one does.
    window: Option<u32>,
    /// How many rows there are for the id, and how many read pictures.
    rows: u32,
    pictures: u32,
}

impl Known {
    /// Adds one row's answer to what the rows so far say.
    fn add(&mut self, window: Option<u32>, pictures: bool) {
        self.window = match (self.window, window) {
            (Some(known), Some(window)) => Some(known.min(window)),
            (known, window) => known.or(window),
        };
        self.rows += 1;
        self.pictures += u32::from(pictures);
    }
}

impl ModelIndex {
    fn of(catalog: &Catalog) -> Self {
        let mut index = Self::default();
        for spec in catalog.iter() {
            let window = spec.context_window.filter(|window| *window > 0);
            index
                .bare
                .entry(bare(&spec.id))
                .or_default()
                .add(window, spec.input.image);
        }
        index
    }

    /// The window the catalog knows for `model`, by the id without its
    /// `vendor/` prefix.
    pub(crate) fn window(&self, model: &str) -> Option<u32> {
        self.known(model).and_then(|known| known.window)
    }

    /// Whether the catalog knows `model` reads pictures, by the id without its
    /// `vendor/` prefix; `None` when it lists no such id.
    pub(crate) fn images(&self, model: &str) -> Option<bool> {
        self.known(model)
            .map(|known| known.pictures * 2 >= known.rows)
    }

    fn known(&self, model: &str) -> Option<&Known> {
        self.bare.get(&bare(model))
    }
}

/// An id without the vendor its provider prefixes it with, in lowercase.
fn bare(id: &str) -> String {
    id.rsplit_once('/')
        .map_or(id, |(_, name)| name)
        .to_ascii_lowercase()
}

pub(super) fn vendor(connection: &Connection) -> Option<&'static str> {
    use super::adapters::Adapter;
    let adapter = Adapter::parse(&connection.adapter);
    let host = url::Url::parse(&connection.endpoint).ok()?;
    Some(
        match (adapter.map(|adapter| adapter.name), host.host_str()?) {
            (Some("openrouter"), "openrouter.ai") => "openrouter",
            (Some("anthropic"), "api.anthropic.com") => "anthropic",
            (Some("gemini"), "generativelanguage.googleapis.com") => "google",
            (Some("openai"), _) | (_, "api.openai.com") => "openai",
            (_, "api.ai.sakura.ad.jp") => "sakura",
            _ => return None,
        },
    )
}

async fn download(http: &reqwest::Client) -> anyhow::Result<Catalog> {
    let response = http
        .get("https://models.dev/api.json")
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    let bytes = crate::model::bounded_body(response, 16 * 1024 * 1024).await?;
    let (catalog, _) = Catalog::from_models_dev(std::str::from_utf8(&bytes)?)?;
    anyhow::ensure!(catalog.iter().next().is_some(), "empty model catalog");
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::catalog::ReasoningSupport;

    /// A catalog holding one OpenAI model that reasons exactly as described.
    fn catalog_with(model: &str, reasoning: ReasoningSupport) -> ModelCatalog {
        let provider = ProviderId::catalog("openai").expect("a known vendor");
        let mut catalog = Catalog::builtin().clone();
        catalog.insert(ModelSpec::new(provider, model).with_reasoning(reasoning));
        ModelCatalog(Arc::new(parking_lot::RwLock::new(Some(catalog))))
    }

    fn connection() -> Connection {
        Connection {
            adapter: "openai".into(),
            endpoint: "https://api.openai.com/v1".into(),
            ..Default::default()
        }
    }

    fn listed(levels: Vec<completion::Effort>, can_disable: bool) -> ReasoningSupport {
        ReasoningSupport::Listed {
            levels,
            budget: None,
            can_disable,
            default: None,
        }
    }

    /// A model the catalog lets turn its reasoning off offers Off below the
    /// levels it lists, and one that cannot offers only its levels.
    #[test]
    fn reasoning_off_is_offered_only_by_a_model_that_can_disable_it() {
        let model = "test-reasoner";
        let levels = || vec![completion::Effort::Low, completion::Effort::High];
        assert_eq!(
            catalog_with(model, listed(levels(), true)).reasoning_levels(&connection(), model),
            [
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::High
            ]
        );
        assert_eq!(
            catalog_with(model, listed(levels(), false)).reasoning_levels(&connection(), model),
            [ReasoningEffort::Low, ReasoningEffort::High]
        );
        // A level the catalog lists stays in the order the catalog gives it.
        assert_eq!(
            catalog_with(
                model,
                listed(
                    vec![completion::Effort::Minimal, completion::Effort::Max],
                    true
                )
            )
            .reasoning_levels(&connection(), model),
            [
                ReasoningEffort::Off,
                ReasoningEffort::Minimal,
                ReasoningEffort::Max
            ]
        );
    }

    /// A catalog whose rows are the given `(vendor, id, window, pictures)`
    /// quadruples. The vendor is declared, so a row of a reseller this build
    /// has no preset for is filed like any other.
    fn index_of(rows: &[(&str, &str, u32, bool)]) -> ModelIndex {
        let mut catalog = Catalog::builtin().clone();
        for (vendor, id, window, pictures) in rows {
            let provider = ProviderId::declare(vendor).expect("a vendor");
            let mut spec = ModelSpec::new(provider, *id).with_context_window(*window);
            spec.input.image = *pictures;
            catalog.insert(spec);
        }
        ModelIndex::of(&catalog)
    }

    /// A model reached on a gateway is sized by whichever provider the catalog
    /// files its id under, whatever case it is spelled in.
    #[test]
    fn a_model_id_is_found_across_providers_in_any_case() {
        let windows = index_of(&[
            ("openrouter", "acme/work-model", 200_000, false),
            ("openai", "work-model", 128_000, false),
        ]);
        assert_eq!(windows.window("work-model"), Some(128_000));
        assert_eq!(windows.window("WORK-MODEL"), Some(128_000));
        // The prefixed spelling is the same model, so it takes the same rows.
        assert_eq!(windows.window("acme/work-model"), Some(128_000));
        assert_eq!(windows.window("nobody/knows-this"), None);
    }

    /// A model id a gateway prefixes is found without its prefix, and every row
    /// of that model votes whatever prefix its provider writes, so the smallest
    /// window wins for the id.
    #[test]
    fn a_prefixed_id_is_found_without_its_prefix_and_the_smallest_window_wins() {
        let windows = index_of(&[
            (
                "openrouter",
                "deepseek/deepseek-v4.1-flash-1017",
                163_840,
                false,
            ),
            (
                "together",
                "deepseek/deepseek-v4.1-flash-1017",
                65_536,
                false,
            ),
            ("groq", "deepseek-v4.1-flash-1017", 131_072, false),
            ("deepseek", "someone/solo-model", 32_768, false),
        ]);
        // The full id across its providers: the smallest of the three.
        assert_eq!(
            windows.window("deepseek/deepseek-v4.1-flash-1017"),
            Some(65_536)
        );
        // An id a provider lists itself is one row of the same model, not an
        // answer of its own.
        assert_eq!(windows.window("deepseek-v4.1-flash-1017"), Some(65_536));
        // An id only ever listed with a prefix is still found without it.
        assert_eq!(windows.window("solo-model"), Some(32_768));
        assert_eq!(windows.window("someone/solo-model"), Some(32_768));
    }

    /// One row writing a model's id bare and two others prefixing it, as the
    /// real catalog lists `deepseek-v4.1-flash-1017`: the lone text-only row
    /// cannot decide that the model reads no pictures.
    #[test]
    fn no_single_row_decides_whether_a_model_reads_pictures() {
        let index = index_of(&[
            ("azure", "deepseek-v4.1-flash-1017", 1_000_000, false),
            (
                "openrouter",
                "deepseek/deepseek-v4.1-flash-1017",
                1_048_576,
                true,
            ),
            (
                "together",
                "deepseek-ai/DeepSeek-V4.1-Flash-1017",
                1_048_576,
                true,
            ),
        ]);
        assert_eq!(index.images("deepseek-v4.1-flash-1017"), Some(true));
        assert_eq!(
            index.images("deepseek/deepseek-v4.1-flash-1017"),
            Some(true)
        );
        assert_eq!(index.window("deepseek-v4.1-flash-1017"), Some(1_000_000));
    }

    /// An id reads pictures when at least half of its rows say so, so that one
    /// reseller stripping them cannot decide for the model, and a row that
    /// names no window still votes.
    #[test]
    fn an_id_reads_pictures_when_at_least_half_of_its_rows_say_so() {
        let index = index_of(&[
            ("openrouter", "acme/vision-model", 0, true),
            ("together", "acme/vision-model", 0, true),
            ("groq", "acme/vision-model", 0, false),
            ("openai", "acme/text-model", 0, true),
            ("anthropic", "acme/text-model", 0, false),
            ("groq", "acme/text-model", 0, false),
            ("deepseek", "someone/split-model", 0, true),
            ("together", "someone/split-model", 0, false),
        ]);
        // Two of three rows read pictures.
        assert_eq!(index.images("acme/vision-model"), Some(true));
        // Found without a `vendor/` prefix and in any case, as its window is.
        assert_eq!(index.images("vision-model"), Some(true));
        assert_eq!(index.images("VISION-MODEL"), Some(true));
        // One of three rows does not.
        assert_eq!(index.images("acme/text-model"), Some(false));
        assert_eq!(index.images("TEXT-MODEL"), Some(false));
        // Half of the rows is enough.
        assert_eq!(index.images("split-model"), Some(true));
        // An id the catalog does not list has no answer at all.
        assert_eq!(index.images("nobody/knows-this"), None);
    }

    /// One catalog holding the given `(vendor, id, pictures)` rows, and the
    /// index it is read by.
    fn pictured(rows: &[(&str, &str, bool)]) -> (ModelCatalog, ModelIndex) {
        let mut catalog = Catalog::builtin().clone();
        for (vendor, id, pictures) in rows {
            let provider = ProviderId::catalog(vendor).expect("a known vendor");
            let mut spec = ModelSpec::new(provider, *id).with_context_window(128_000);
            spec.input.image = *pictures;
            catalog.insert(spec);
        }
        let index = ModelIndex::of(&catalog);
        let catalog = ModelCatalog(Arc::new(parking_lot::RwLock::new(Some(catalog))));
        (catalog, index)
    }

    /// What the host settles on for one model, as its callers read it.
    fn reads(
        catalog: &ModelCatalog,
        index: &ModelIndex,
        connection: &Connection,
        model: &str,
        manual: Option<bool>,
    ) -> bool {
        catalog
            .metadata(connection, model, manual, index)
            .image_input
    }

    /// Pictures are settled in one order: the person's answer, which wins
    /// either way, then the row of the connection's vendor, then what the id
    /// alone is known to read, and otherwise the model reads none.
    #[test]
    fn pictures_are_settled_by_the_person_then_the_rows_vendor_then_the_id() {
        let (catalog, index) = pictured(&[
            ("openai", "fixture-vision", true),
            ("openai", "fixture-text", false),
            ("openrouter", "acme/elsewhere-vision", true),
            ("openrouter", "acme/elsewhere-text", false),
        ]);
        let gateway = Connection {
            adapter: "openai-compatible".into(),
            endpoint: "https://harbor.example/v1".into(),
            ..Default::default()
        };
        // A gateway maps no vendor, so only the id alone can answer.
        assert!(reads(
            &catalog,
            &index,
            &gateway,
            "acme/elsewhere-vision",
            None
        ));
        assert!(reads(&catalog, &index, &gateway, "ELSEWHERE-VISION", None));
        assert!(!reads(
            &catalog,
            &index,
            &gateway,
            "acme/elsewhere-text",
            None
        ));
        assert!(!reads(
            &catalog,
            &index,
            &gateway,
            "acme/unknown-model",
            None
        ));
        // The vendor's own row answers for the models it lists.
        assert!(reads(
            &catalog,
            &index,
            &connection(),
            "fixture-vision",
            None
        ));
        assert!(!reads(
            &catalog,
            &index,
            &connection(),
            "fixture-text",
            None
        ));
        // The person's answer wins either way, against the row and against the
        // id alike.
        assert!(!reads(
            &catalog,
            &index,
            &connection(),
            "fixture-vision",
            Some(false)
        ));
        assert!(reads(
            &catalog,
            &index,
            &connection(),
            "fixture-text",
            Some(true)
        ));
        assert!(!reads(
            &catalog,
            &index,
            &gateway,
            "acme/elsewhere-vision",
            Some(false)
        ));
        assert!(reads(
            &catalog,
            &index,
            &gateway,
            "acme/unknown-model",
            Some(true)
        ));
    }

    /// A turn's history is sized without asking anything: the person's number,
    /// the vendor's row, the id alone, then the default.
    #[test]
    fn a_history_budget_is_sized_from_what_the_host_already_knows() {
        let (catalog, _) = pictured(&[
            ("openai", "fixture-window", true),
            ("openrouter", "acme/elsewhere-window", true),
        ]);
        let gateway = Connection {
            adapter: "openai-compatible".into(),
            endpoint: "https://harbor.example/v1".into(),
            ..Default::default()
        };
        // The person's number wins over everything.
        assert_eq!(
            catalog.history_window(&gateway, "acme/elsewhere-window", Some(32_768)),
            32_768
        );
        // Then the row of a vendor the connection maps.
        assert_eq!(
            catalog.history_window(&connection(), "fixture-window", None),
            128_000
        );
        // Then what the id alone is known to hold, which is what a gateway
        // needs: its own row does not exist.
        assert_eq!(
            catalog.history_window(&gateway, "acme/elsewhere-window", None),
            128_000
        );
        // Nothing knowing it leaves the default standing.
        assert_eq!(
            catalog.history_window(&gateway, "acme/unknown-window", None),
            super::super::context::DEFAULT_CONTEXT_WINDOW
        );
    }
}
