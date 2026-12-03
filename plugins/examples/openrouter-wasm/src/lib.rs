//! Core ABI example. HTTP and credentials remain owned by the ene broker.
//!
//! Generation is a raw OpenAI-compatible exchange: the host's rig wire builds
//! the request, this guest forwards it through the broker, and the host decodes
//! the reply. The guest does not parse SSE or assemble tool calls.
#[cfg(target_family = "wasm")]
mod guest {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ene_plugin::*;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    const MAX_RESPONSE: usize = 8 * 1024 * 1024;
    /// The most bytes a response handle the host hands back may occupy.
    const MAX_HANDLE_BYTES: usize = 1024;

    /// One brokered response plus the handle still open on it.
    ///
    /// The handle is closed on drop, so an error on any read path releases the
    /// response instead of leaking it until the invocation ends.
    struct BrokerResponse {
        chunk: HttpChunk,
        handle: Option<String>,
    }

    impl BrokerResponse {
        fn open(request: HttpRequest) -> Result<Self, Failure> {
            let chunk = http_open(request)?;
            let handle = (!chunk.done).then(|| chunk.handle.clone());
            Ok(Self { chunk, handle })
        }

        fn read(&mut self) -> Result<(), Failure> {
            let handle = self
                .handle
                .as_ref()
                .ok_or_else(|| Failure::new("read after EOF"))?
                .clone();
            let chunk = http_read(handle.clone())?;
            if chunk.done {
                self.handle = None;
            }
            if chunk.handle != handle {
                return Err(Failure::new("changed response handle"));
            }
            self.chunk = chunk;
            Ok(())
        }
    }

    impl Drop for BrokerResponse {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // The invocation is already unwinding or done, so the host's
                // reply to a close has nowhere to go.
                drop(http_close(handle));
            }
        }
    }

    /// The byte count `encoded` decodes to, refusing anything the host could
    /// not have written as base64.
    ///
    /// Counting the length avoids decoding a chunk twice: the bytes are copied
    /// by `Event::Http` as they are, so the guest only needs the size to bound
    /// the response.
    fn decoded_len(encoded: &str) -> Result<usize, Failure> {
        let bytes = encoded.as_bytes();
        if !bytes.len().is_multiple_of(4) {
            return Err(Failure::new("invalid base64"));
        }
        let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 {
            return Err(Failure::new("invalid base64"));
        }
        let body = &bytes[..bytes.len() - padding];
        let canonical = body
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'));
        if !canonical {
            return Err(Failure::new("invalid base64"));
        }
        Ok(bytes.len() / 4 * 3 - padding)
    }

    fn check_chunk(chunk: &HttpChunk) -> Result<usize, Failure> {
        if !(200..300).contains(&chunk.status) {
            return Err(Failure::new("HTTP failure"));
        }
        if chunk.handle.len() > MAX_HANDLE_BYTES
            || chunk.headers.len() > MAX_HTTP_HEADER_FIELDS
            || chunk
                .headers
                .iter()
                .map(|(key, value)| key.len().saturating_add(value.len()))
                .sum::<usize>()
                > MAX_HTTP_HEADER_BYTES
        {
            return Err(Failure::new("HTTP metadata limit"));
        }
        decoded_len(&chunk.data_base64)
    }

    /// Forwards the host's OpenAI-compatible request through the broker.
    /// Chunks go to the host verbatim; the host's rig wire decodes them.
    fn forward(request: HttpRequest) -> Result<(), Failure> {
        let mut response = BrokerResponse::open(request)?;
        let mut total = 0usize;
        loop {
            total += check_chunk(&response.chunk)?;
            if total > MAX_RESPONSE {
                return Err(Failure::new("response limit"));
            }
            emit(Event::Http {
                chunk: response.chunk.clone(),
            })?;
            if response.chunk.done {
                break;
            }
            response.read()?;
        }
        Ok(())
    }

    /// Reads the provider's model list. This is a JSON document, not an SSE
    /// stream, so it stays a whole-body read.
    fn list_models(endpoint: &str, options: &Value) -> Result<(), Failure> {
        // The connection chooses the upstream; the model list is the same
        // endpoint the generation requests are routed to.
        let upstream = options
            .get("upstream")
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::new("missing upstream option"))?;
        let request = HttpRequest {
            method: "GET".into(),
            url: format!(
                "{}/models?providers={upstream}",
                endpoint.trim_end_matches('/')
            ),
            headers: BTreeMap::new(),
            body_base64: None,
            stream: false,
        };
        let mut response = BrokerResponse::open(request)?;
        let mut pending = Vec::new();
        loop {
            if !(200..300).contains(&response.chunk.status) {
                return Err(Failure::new("HTTP failure"));
            }
            STANDARD
                .decode_vec(&response.chunk.data_base64, &mut pending)
                .map_err(|_| Failure::new("invalid base64"))?;
            if pending.len() > MAX_RESPONSE {
                return Err(Failure::new("response limit"));
            }
            if response.chunk.done {
                break;
            }
            response.read()?;
        }
        let value: Value = serde_json::from_slice(&pending)?;
        let models = value["data"]
            .as_array()
            .ok_or_else(|| Failure::new("missing models"))?;
        if models.len() > 32768 {
            return Err(Failure::new("model count limit"));
        }
        let models = models
            .iter()
            .map(|model| {
                let id = model["id"]
                    .as_str()
                    .ok_or_else(|| Failure::new("missing id"))?;
                Ok(Model {
                    id: id.into(),
                    name: model["name"].as_str().unwrap_or(id).into(),
                })
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        emit(Event::Models { models })?;
        Ok(())
    }

    ene_plugin::export! {
        pub fn ene_initialize() -> Result<LlmCapabilities, Failure> {
            Ok(LlmCapabilities {
                streaming_text: true,
                model_list: true,
                tool_calls: true,
                openai_http: true,
                ..LlmCapabilities::default()
            })
        }
    }

    ene_plugin::export! {
        pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
            match operation {
                Operation::GenerateHttp { request } => forward(request)?,
                Operation::ListModels { endpoint, options } => {
                    list_models(&endpoint, &options)?;
                }
                _ => return Err(Failure::new("unsupported operation")),
            }
            Ok(json!({}))
        }
    }
}
