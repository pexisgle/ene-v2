use crate::error::invalid;
use anyhow::Result;
use ene_rpc as w;

pub(super) fn validate(value: &w::Companion) -> Result<()> {
    if value.name.trim().is_empty() {
        return Err(invalid("companion name required"));
    }
    super::validate_profile(&value.profile)?;
    if value.avatar.len() > 4096
        || value.voice.len() > 256
        || value.voice_tuning.style.len() > 2_000
        || value
            .size_percent
            .is_some_and(|value| !(50.0..=200.0).contains(&value))
    {
        return Err(invalid("invalid companion settings"));
    }
    Ok(())
}
