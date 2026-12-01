//! Guest used to verify both SDK speech transports against the host broker.
#[cfg(target_family = "wasm")]
mod guest {
    use ene_plugin::*;
    use serde_json::{Value, json};

    #[plugin_fn]
    pub fn ene_initialize() -> FnResult<Json<Value>> {
        Ok(Json(json!({})))
    }

    #[plugin_fn]
    pub fn ene_invoke(Json(operation): Json<Operation>) -> FnResult<Json<Value>> {
        let Operation::Synthesize { request } = operation else {
            return Err(extism_pdk::Error::msg("expected synthesis").into());
        };
        if request.voice == "events" {
            emit(Event::Audio {
                data_base64: "AQI=".into(),
                sample_rate: 16_000,
                done: true,
            })?;
            return Ok(Json(Value::Null));
        }
        let source = http_open(HttpRequest {
            url: request.endpoint,
            method: "GET".into(),
            headers: Default::default(),
            body_base64: None,
            stream: true,
        })?;
        Ok(Json(serde_json::to_value(SynthesisResult {
            handle: source.handle,
            sample_rate: 16_000,
            format: AudioFormat::Pcm16,
            bytes: if request.voice == "incomplete" { 3 } else { 2 },
        })?))
    }
}
