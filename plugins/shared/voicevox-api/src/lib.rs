//! VOICEVOX-compatible speech API used by the bundled providers.
#![cfg(target_family = "wasm")]

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_plugin::*;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Speaker {
    name: String,
    styles: Vec<Style>,
}
#[derive(Deserialize)]
struct Style {
    id: u64,
    name: String,
}

/// List speaker styles at the endpoint selected by the host.
pub fn voices(endpoint: &str) -> Result<Value, Failure> {
    let base = endpoint.trim_end_matches('/');
    let speakers: Vec<Speaker> = http_json(HttpRequest::get(format!("{base}/speakers")))?;
    let mut voices = Vec::new();
    for speaker in speakers {
        for style in speaker.styles {
            let label = format!("{}:{}（{}）", style.id, speaker.name, style.name);
            voices.push(Model {
                id: label.clone(),
                name: label,
            });
        }
    }
    Ok(serde_json::to_value(voices)?)
}

fn can_stream(base: &str) -> Result<bool, Failure> {
    let reply = HttpReader::open(HttpRequest::get(format!("{base}/engine_manifest")))?;
    if matches!(reply.status(), 404 | 405) {
        return Ok(false);
    }
    reply.ensure_success()?;
    let manifest: Value = serde_json::from_reader(std::io::BufReader::new(reply))
        .map_err(|_| Failure::new("invalid_engine_manifest"))?;
    Ok(manifest["supported_features"]["streaming_synthesis"].as_bool() == Some(true))
}

fn route(base: &str, options: &Value, key: &str, default: &str) -> Result<String, Failure> {
    let path = options
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(default);
    let path = path.strip_prefix('/').unwrap_or(path);
    if path.len() > 2048
        || path.contains(['?', '#', '\\'])
        || path.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.contains(char::is_whitespace)
        })
    {
        return Err(Failure::new("invalid_voicevox_path"));
    }
    Ok(format!("{base}/{path}"))
}

/// Synthesize speech and send PCM chunks to the host as they arrive.
pub fn synthesize(request: &SynthesisRequest) -> Result<Value, Failure> {
    let base = request.endpoint.trim_end_matches('/');
    let chosen = if request.voice.trim().is_empty() {
        &request.model
    } else {
        &request.voice
    };
    let speaker = match chosen.split(':').next().unwrap_or("").trim() {
        "" => request.options["speaker"].as_u64().unwrap_or(3),
        id => id
            .parse::<u64>()
            .map_err(|_| Failure::new("invalid_voicevox_style"))?,
    };
    let speaker = speaker.to_string();
    let query_url = route(base, &request.options, "audio_query_path", "audio_query")?;
    let parameters = form_urlencoded::Serializer::new(String::new())
        .append_pair("speaker", &speaker)
        .append_pair("text", &request.text)
        .finish();
    let mut operation = HttpRequest::get(format!("{query_url}?{parameters}"));
    operation.method = "POST".into();
    let mut query: Value = http_json(operation)?;
    let query = query
        .as_object_mut()
        .ok_or_else(|| Failure::new("invalid_audio_query"))?;
    query.insert("speedScale".into(), json!(request.speed));
    query.insert("pitchScale".into(), json!(request.pitch()));
    query.insert("outputStereo".into(), json!(false));
    if let Ok(value) = request.style().parse::<f32>()
        && value.is_finite()
    {
        query.insert("intonationScale".into(), json!(value.clamp(0., 2.)));
    }
    let post = |key, path| {
        let url = route(base, &request.options, key, path)?;
        HttpReader::open(HttpRequest::post_json(
            format!("{url}?speaker={speaker}"),
            query,
        )?)
    };
    let audio = if can_stream(base)? {
        let response = post("streaming_synthesis_path", "streaming_synthesis")?;
        if matches!(response.status(), 404 | 405) {
            drop(response);
            post("synthesis_path", "synthesis")?
        } else {
            response
        }
    } else {
        post("synthesis_path", "synthesis")?
    };
    audio.ensure_success()?;
    wav::stream_wav(audio, |samples, sample_rate| {
        emit(Event::Audio {
            data_base64: STANDARD.encode(samples),
            sample_rate,
            done: false,
        })
    })?;
    emit(Event::Audio {
        data_base64: String::new(),
        sample_rate: 0,
        done: true,
    })?;
    Ok(Value::Null)
}
