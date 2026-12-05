use crate::error::invalid;
use anyhow::Result;
use ene_rpc as w;

pub(super) fn validate_overrides(value: &w::Companion) -> Result<()> {
    if let Some(avatar) = value.avatar_override.as_option()
        && (avatar
            .model
            .as_ref()
            .is_some_and(|model| model.len() > 4096)
            || avatar.monitor.as_ref().is_some_and(|name| name.len() > 256)
            || avatar
                .position
                .as_option()
                .is_some_and(|position| !position.x.is_finite() || !position.y.is_finite())
            || avatar
                .size_percent
                .is_some_and(|value| !(50.0..=200.0).contains(&value)))
    {
        return Err(invalid("invalid companion avatar override"));
    }
    if let Some(voice) = value.voice_override.as_option()
        && (voice
            .speaker
            .as_ref()
            .is_some_and(|speaker| speaker.len() > 256)
            || voice
                .style
                .as_ref()
                .is_some_and(|style| style.len() > 2_000)
            || voice
                .speed
                .is_some_and(|value| !(0.5..=2.0).contains(&value))
            || voice
                .pitch
                .is_some_and(|value| !(-0.15..=0.15).contains(&value)))
    {
        return Err(invalid("invalid companion voice override"));
    }
    Ok(())
}
