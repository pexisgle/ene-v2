use ene_rpc::{Connection, ModelMetadata};
use rig_core::{
    catalog::{Catalog, ModelSpec},
    providers::registry::ProviderId,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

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

    pub(crate) fn metadata(&self, connection: &Connection, model: &str) -> ModelMetadata {
        let mut result = ModelMetadata {
            id: model.to_owned(),
            label: model.to_owned(),
            embedding_dimensions: embedding_dimensions(connection, model),
            ..Default::default()
        };
        if let Some(spec) = self.spec(connection, model) {
            result.label.clone_from(&spec.display_name);
            result.context_window = spec.context_window.unwrap_or_default();
            result.max_output_tokens = spec.max_output_tokens.unwrap_or_default();
            result.image_input = spec.input.image;
        }
        result
    }
}

fn vendor(connection: &Connection) -> Option<&'static str> {
    let host = url::Url::parse(&connection.endpoint).ok()?;
    match (connection.adapter.as_str(), host.host_str()?) {
        ("openrouter", "openrouter.ai") => Some("openrouter"),
        ("anthropic", "api.anthropic.com") => Some("anthropic"),
        ("gcp.gemini", "generativelanguage.googleapis.com") => Some("google"),
        ("google-agent-platform", "aiplatform.googleapis.com") => Some("google"),
        (_, "api.openai.com") => Some("openai"),
        (_, "api.ai.sakura.ad.jp") => Some("sakura"),
        _ => None,
    }
}

pub(crate) fn embedding_dimensions(connection: &Connection, model: &str) -> u32 {
    if connection.adapter != "sakura" && vendor(connection) != Some("sakura") {
        return 0;
    }
    ene_rpc::provider_choices::embedding_model_dimensions("sakura", model)
}

async fn download(http: &reqwest::Client) -> anyhow::Result<Catalog> {
    let mut response = http
        .get("https://models.dev/api.json")
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            bytes.len() + chunk.len() <= 16 * 1024 * 1024,
            "model catalog exceeds limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    let (catalog, _) = Catalog::from_models_dev(std::str::from_utf8(&bytes)?)?;
    anyhow::ensure!(catalog.iter().next().is_some(), "empty model catalog");
    Ok(catalog)
}
