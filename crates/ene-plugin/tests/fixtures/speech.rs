//! Guest used to verify both SDK speech transports against the host broker.
#[cfg(target_family = "wasm")]
mod guest {
    use ene_plugin::*;
    use serde_json::{Value, json};

    ene_plugin::export! {
        pub fn ene_initialize() -> Result<Value, Failure> {
            Ok(json!({}))
        }
    }

    ene_plugin::export! {
        pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
            let Operation::Synthesize { request } = operation else {
                return Err(Failure::new("expected synthesis"));
            };
            if request.voice == "events" {
                emit(Event::Audio {
                    data_base64: "AQI=".into(),
                    sample_rate: 16_000,
                    done: true,
                })?;
                return Ok(Value::Null);
            }
            let source = http_open(HttpRequest {
                url: request.endpoint,
                method: "GET".into(),
                headers: Default::default(),
                body_base64: None,
                stream: true,
            })?;
            Ok(serde_json::to_value(SynthesisResult {
                handle: source.handle,
                sample_rate: 16_000,
                format: AudioFormat::Pcm16,
                bytes: if request.voice == "incomplete" { 3 } else { 2 },
            })?)
        }
    }
}
