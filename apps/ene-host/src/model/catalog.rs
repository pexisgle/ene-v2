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

    /// The windows the catalog records for its model ids across every provider
    /// it lists, for a model no vendor can be asked about by name.
    pub(crate) fn windows(&self) -> ModelWindows {
        let fetched = self.0.read();
        ModelWindows::of(fetched.as_ref().unwrap_or_else(|| Catalog::builtin()))
    }

    pub(crate) fn metadata(&self, connection: &Connection, model: &str) -> ModelMetadata {
        let mut result = ModelMetadata::default();
        if let Some(spec) = self.spec(connection, model) {
            result.context_window = spec.context_window.unwrap_or_default();
            result.max_output_tokens = spec.max_output_tokens.unwrap_or_default();
            result.image_input = spec.input.image;
            result.reasoning_supported = Some(spec.reasoning.supported());
        }
        result
    }

    /// The reasoning effort levels `model` accepts on `connection`.
    ///
    /// A model the catalog does not list is answered from its provider's table,
    /// so a selection is never refused for a model the host cannot look up.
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
        ene_core::reasoning::levels(&connection.adapter, supported, listed.as_deref())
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

/// The context windows the catalog records for its model ids, gathered across
/// every provider it lists.
///
/// A gateway serves model ids the catalog files under someone else's vendor, so
/// a model reached on one is looked up by id alone: its own id first, then the
/// id without a `vendor/` prefix, in any case. Several providers may list the
/// same id with different windows; the smallest is taken, because a prompt
/// sized for the smaller one still fits the larger.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModelWindows {
    /// The smallest window every full id is listed with.
    exact: HashMap<String, u32>,
    /// The smallest window every id without its `vendor/` prefix is listed
    /// with.
    bare: HashMap<String, u32>,
}

impl ModelWindows {
    fn of(catalog: &Catalog) -> Self {
        let mut windows = Self::default();
        for spec in catalog.iter() {
            let Some(window) = spec.context_window.filter(|window| *window > 0) else {
                continue;
            };
            windows
                .exact
                .entry(spec.id.to_ascii_lowercase())
                .and_modify(|known| *known = (*known).min(window))
                .or_insert(window);
            windows
                .bare
                .entry(bare(&spec.id))
                .and_modify(|known| *known = (*known).min(window))
                .or_insert(window);
        }
        windows
    }

    /// The window the catalog knows for `model`, by its id or the id without a
    /// `vendor/` prefix.
    pub(crate) fn window(&self, model: &str) -> Option<u32> {
        self.exact
            .get(&model.to_ascii_lowercase())
            .or_else(|| self.bare.get(&bare(model)))
            .copied()
    }
}

/// An id without the vendor its provider prefixes it with, in lowercase.
fn bare(id: &str) -> String {
    id.rsplit_once('/')
        .map_or(id, |(_, name)| name)
        .to_ascii_lowercase()
}

pub(super) fn vendor(connection: &Connection) -> Option<&'static str> {
    let host = url::Url::parse(&connection.endpoint).ok()?;
    match (connection.adapter.as_str(), host.host_str()?) {
        ("openrouter", "openrouter.ai") => Some("openrouter"),
        ("anthropic", "api.anthropic.com") => Some("anthropic"),
        ("gemini", "generativelanguage.googleapis.com") => Some("google"),
        ("openai", _) | (_, "api.openai.com") => Some("openai"),
        (_, "api.ai.sakura.ad.jp") => Some("sakura"),
        _ => None,
    }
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

    /// A catalog whose rows are the given `(vendor, id, window)` triples.
    fn windows_of(rows: &[(&str, &str, u32)]) -> ModelWindows {
        let mut catalog = Catalog::builtin().clone();
        for (vendor, id, window) in rows {
            let provider = ProviderId::catalog(vendor).expect("a known vendor");
            catalog.insert(ModelSpec::new(provider, *id).with_context_window(*window));
        }
        ModelWindows::of(&catalog)
    }

    /// A model reached on a gateway is sized by whichever provider the catalog
    /// files its id under, whatever case it is spelled in.
    #[test]
    fn a_model_id_is_found_across_providers_in_any_case() {
        let windows = windows_of(&[
            ("openrouter", "acme/work-model", 200_000),
            ("openai", "work-model", 128_000),
        ]);
        assert_eq!(windows.window("work-model"), Some(128_000));
        assert_eq!(windows.window("WORK-MODEL"), Some(128_000));
        assert_eq!(windows.window("acme/work-model"), Some(200_000));
        assert_eq!(windows.window("nobody/knows-this"), None);
    }

    /// A model id a gateway prefixes is found without its prefix, and an id
    /// several providers size differently takes the smallest window.
    #[test]
    fn a_prefixed_id_is_found_without_its_prefix_and_the_smallest_window_wins() {
        let windows = windows_of(&[
            ("openrouter", "deepseek/deepseek-v4.1-flash-1017", 163_840),
            ("together", "deepseek/deepseek-v4.1-flash-1017", 65_536),
            ("groq", "deepseek-v4.1-flash-1017", 131_072),
            ("deepseek", "someone/solo-model", 32_768),
        ]);
        // The full id across its providers: the smallest of the two.
        assert_eq!(
            windows.window("deepseek/deepseek-v4.1-flash-1017"),
            Some(65_536)
        );
        // An id a provider lists itself is answered exactly, not by prefix.
        assert_eq!(windows.window("deepseek-v4.1-flash-1017"), Some(131_072));
        // An id only ever listed with a prefix is still found without it.
        assert_eq!(windows.window("solo-model"), Some(32_768));
        assert_eq!(windows.window("someone/solo-model"), Some(32_768));
    }
}
