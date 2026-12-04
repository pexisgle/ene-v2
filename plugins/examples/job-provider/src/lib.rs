//! An LLM with a submit/poll protocol. The host owns all network I/O and credentials.
#[cfg(target_family = "wasm")]
mod guest {
    use ene_plugin::*;
    use serde::Deserialize;
    use serde_json::{Value, json};

    #[derive(Deserialize)]
    struct Job {
        id: String,
    }

    #[derive(Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    enum Status {
        Pending {
            retry_ms: u32,
        },
        Progress {
            text: String,
        },
        Finished {
            text: String,
            usage: GenerationUsage,
        },
        Tool {
            id: String,
            name: String,
            arguments: Value,
            context: Value,
        },
    }

    #[derive(Deserialize)]
    struct Deployments {
        models: Vec<Model>,
        next_page: Option<u32>,
    }

    fn list(endpoint: &str) -> Result<Vec<Model>, Failure> {
        let base = endpoint.trim_end_matches('/');
        let mut models = Vec::new();
        let mut page = 1;
        loop {
            let response: Deployments =
                http_json(HttpRequest::get(format!("{base}/deployments?page={page}")))?;
            if models.len() + response.models.len() > 32_768 {
                return Err(Failure::new("model_list_too_large"));
            }
            models.extend(response.models);
            match response.next_page {
                None => return Ok(models),
                Some(next) if next > page => page = next,
                Some(_) => return Err(Failure::new("invalid_next_page")),
            }
        }
    }

    fn generate(request: &GenerationRequest) -> Result<(), Failure> {
        let base = request.endpoint.trim_end_matches('/');
        let job: Job = http_json(HttpRequest::post_json(
            format!("{base}/jobs"),
            &json!({
                "deployment": request.model,
                "conversation": request.messages,
                "functions": request.tools,
                "max_output": request.max_tokens,
            }),
        )?)?;
        if job.id.is_empty()
            || !job
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(Failure::new("invalid_job_id"));
        }
        let url = format!("{base}/jobs/{}", job.id);
        loop {
            match http_json(HttpRequest::get(&url))? {
                Status::Pending { retry_ms } => http_wait(retry_ms)?,
                Status::Progress { text } => GenerationEvent::Text { text }.emit()?,
                Status::Finished { text, usage } => {
                    GenerationEvent::Text { text }.emit()?;
                    return GenerationEvent::Finish {
                        reason: GenerationStop::Stop,
                        usage,
                        context: None,
                    }
                    .emit();
                }
                Status::Tool {
                    id,
                    name,
                    arguments,
                    context,
                } => {
                    GenerationEvent::ToolArguments {
                        id,
                        name: Some(name),
                        fragment: arguments.to_string(),
                    }
                    .emit()?;
                    return GenerationEvent::Finish {
                        reason: GenerationStop::ToolCalls,
                        usage: GenerationUsage::default(),
                        context: Some(context),
                    }
                    .emit();
                }
            }
        }
    }

    ene_plugin::export! {
        pub fn ene_initialize() -> Result<LlmCapabilities, Failure> {
            Ok(LlmCapabilities { generate: true, tool_calls: true, model_list: true })
        }
    }
    ene_plugin::export! {
        pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
            match operation {
                Operation::ListModels { extension: Extension::Llm, endpoint, .. } => {
                    Ok(serde_json::to_value(list(&endpoint)?)?)
                }
                Operation::Generate { request } => {
                    generate(&request)?;
                    Ok(Value::Null)
                }
                _ => Err(Failure::new("unsupported_operation")),
            }
        }
    }
}
