//! The language and embedding calls, and the Rig requests they map to.

use crate::adapters;
use anyhow::{Result, anyhow};
use ene_domain::types::Modality;
use ene_plugin_abi::host::DeltaSender;
use ene_plugin_abi::model::{
    AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    Message, ProviderError, ProviderErrorKind, StreamEvent, TokenUsage, ToolDefinition, ToolName,
    Usage,
};
use futures_util::StreamExt as _;
use rig_core::catalog::ModelFacts;
use rig_core::completion::{CachePoint, CompletionRequest, CompletionResponse};
use rig_core::providers::registry::ProviderConfig;
use rig_core::schemars::Schema;
use rig_core::streaming::Item;

use super::Connection;

/// One language call, streaming deltas to `delta_tx` as they arrive. The host
/// resolves every blob reference to raw image bytes before calling. A receiver
/// that closed stops the sends: the remaining tokens are still collected into
/// the answer, but no further delta is attempted.
pub(crate) async fn language(
    conn: &Connection,
    request: LanguageRequest,
    mut delta_tx: Option<DeltaSender>,
) -> Result<LanguageResponse, ProviderError> {
    conn.require(Modality::Language, "language calls")?;
    let model = conn.rig_config()?.completion_model(
        &request.model,
        conn.rig.clone(),
        ModelFacts::default(),
    );
    let completion = completion_request(&request)?;
    let mut stream = model
        .stream(completion)
        .map_err(|error| conn.rig_failure(&error))?;
    while let Some(item) = stream.next().await {
        let item = item.map_err(|error| conn.rig_failure(&error))?;
        if let Item::Event(StreamEvent::Text { text, .. }) = item {
            let closed = match &delta_tx {
                Some(tx) => tx.send(text).await.is_err(),
                None => false,
            };
            if closed {
                delta_tx = None;
            }
        }
    }
    let response = stream
        .finish()
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    Ok(collected(&response))
}

/// The collected answer of a finished call.
/// The turn keeps its `origin` and every block's provider item, so the next
/// call on the same provider and model replays a reasoning signature
/// verbatim.
fn collected(response: &CompletionResponse) -> LanguageResponse {
    let message = AssistantMessage::new(response.choice.clone())
        .with_origin(Some(response.origin.clone()))
        .with_stop(Some(response.stop()));
    let usage = token_usage(&response.usage);
    // A call the caller aborted or the provider failed reports no finish
    // reason: how it ended lives in the turn's `stop`.
    let finish_reason = if response.aborted.is_some() || response.error.is_some() {
        None
    } else {
        response.finish_reason()
    };
    LanguageResponse {
        message,
        usage,
        finish_reason,
    }
}

/// The usage a Rig answer reported, when it reported any.
fn token_usage(usage: &Usage) -> Option<TokenUsage> {
    let reported =
        usage.input_tokens.is_some() || usage.output_tokens.is_some() || usage.cost.is_some();
    reported.then(|| TokenUsage {
        input_tokens: usage.input_tokens.unwrap_or(0),
        cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
        output_tokens: usage.output_tokens.unwrap_or(0),
        cost_usd: usage.cost.as_ref().map(|cost| cost.total),
        cost_is_estimate: usage.cost.as_ref().is_some_and(|cost| !cost.is_complete()),
    })
}

/// The completion request a language request maps to. The messages are
/// Rig's own, so a past assistant turn goes back exactly as the provider
/// produced it.
fn completion_request(request: &LanguageRequest) -> Result<CompletionRequest> {
    let (last, rest) = request
        .messages
        .split_last()
        .ok_or_else(|| anyhow!("a language request needs at least one message"))?;
    let mut completion = CompletionRequest::new(last.clone()).messages(rest.iter().cloned());
    for tool in &request.tools {
        completion = completion.tool(ToolDefinition::new(
            ToolName::new(tool.name.clone())?,
            tool.description.clone(),
            tool.input_schema.clone(),
        ));
    }
    // The choice never thins the tool list: `none` keeps the tools in
    // place and only forbids calling them.
    completion = completion.tool_choice(request.tool_choice.clone());
    if let Some(effort) = request.reasoning {
        completion = completion.reasoning(effort);
    }
    // The reasoning parts of the history stay reasoning where the target
    // reads them, instead of flattening into plain text.
    completion.foreign_reasoning = true;
    completion.max_tokens = request.max_tokens.map(u64::from);
    completion.temperature = request.temperature.map(f64::from);
    // A value that is not a JSON Schema fails the call with a clear error
    // rather than reaching a provider.
    completion.output_schema = request
        .output_schema
        .clone()
        .map(Schema::try_from)
        .transpose()
        .map_err(|error| anyhow!("the output schema is not a valid JSON Schema: {error}"))?;
    if let Some(end) = request.cache_prefix_end {
        let clamped = end.min(request.messages.len().saturating_sub(1));
        let non_system = request
            .messages
            .iter()
            .take(clamped + 1)
            .filter(|message| !matches!(message, Message::System { .. }))
            .count();
        completion.cache_points.push(if non_system == 0 {
            CachePoint::System
        } else {
            CachePoint::Messages(non_system)
        });
    }
    Ok(completion)
}

/// One embedding call. The vector space is named by the adapter, endpoint
/// and model, never by the connection or its key.
pub(crate) async fn embedding(
    conn: &Connection,
    request: EmbeddingRequest,
) -> Result<EmbeddingResponse, ProviderError> {
    conn.require(Modality::Embedding, "embeddings")?;
    let model = match conn.rig_config()? {
        ProviderConfig::OpenAi(config) => config
            .clone()
            .connect(conn.rig.clone())
            .embedding(&request.model, None)
            .erase(),
        ProviderConfig::Gemini(config) => config
            .clone()
            .connect(conn.rig.clone())
            .embedding(&request.model, None)
            .erase(),
        ProviderConfig::Anthropic(_) => {
            return Err(ProviderError::new(
                ProviderErrorKind::UnsupportedInput,
                "the 'anthropic' adapter does not serve embeddings",
            ));
        }
    };
    let response = model
        .call(request.input.clone())
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    let vectors = response
        .embeddings
        .iter()
        .map(|embedding| embedding.vec.iter().map(|value| *value as f32).collect())
        .collect();
    Ok(EmbeddingResponse {
        vectors,
        space_id: adapters::space_id(conn.spec, &conn.base, &request.model),
        usage: token_usage(&response.usage),
    })
}
