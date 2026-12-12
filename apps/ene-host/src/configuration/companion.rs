use anyhow::Result;
use ene_rpc as w;

pub(super) fn validate(value: &w::Companion) -> Result<()> {
    if value.name.trim().is_empty() {
        return Err(crate::error::reject(ene_rpc::ErrorReason::NameRequired));
    }
    super::validate_profile(&value.profile)?;
    if !(value.avatar.is_empty() || crate::character::is_avatar_id(&value.avatar))
        || value.voices.len() > 32
        || !value.voices.iter().all(valid_voice)
        || value
            .size_percent
            .is_some_and(|value| !(50.0..=200.0).contains(&value))
    {
        return Err(crate::error::reject(ene_rpc::ErrorReason::InvalidCompanion));
    }
    Ok(())
}

/// A voice names its model and speaker briefly, and its settings are one
/// small JSON object. Values outside an engine's range are clamped when it
/// speaks, so a voice saved while its engine is away still works.
fn valid_voice(voice: &w::Voice) -> bool {
    voice.model.len() <= 256
        && voice.voice.len() <= 256
        && voice.speed.is_none_or(|speed| (0.5..=2.0).contains(&speed))
        && voice.params_json.len() <= 4_000
        && (voice.params_json.is_empty()
            || serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                &voice.params_json,
            )
            .is_ok())
}
