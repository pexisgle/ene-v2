//! Projects the live renderer into the client's typed view.

use crate::{
    character::Character,
    desktop::{Output, pick_output, resolved_position},
};
use ene_client_core::avatar::{CharacterSnapshot, MonitorSnapshot, RendererSnapshot};
use ene_client_core::pacing::FrameRate;

pub(super) fn snapshot(
    characters: &[Character],
    outputs: &[Output],
    rate: FrameRate,
) -> RendererSnapshot {
    let characters = characters
        .iter()
        .map(|character| {
            let config = &character.config;
            let output = pick_output(config, outputs);
            let mut resolved = config.clone();
            resolved.monitor = output.map(|output| output.name.clone());
            resolved.position =
                resolved_position(config, output).map(|position| position.to_array());
            let (status, error) = character.state.status();
            CharacterSnapshot {
                character: character.id.clone(),
                status,
                error,
                config: resolved,
                expression: character.expression.clone(),
                lip: character.lip,
                lip_level: character.lip_level,
                expression_weight: character.expression_weight,
                animation_times: character.times(),
            }
        })
        .collect();
    let monitors = outputs
        .iter()
        .map(|output| MonitorSnapshot {
            name: output.name.clone(),
            origin: output.origin.to_array(),
            size: output.size.to_array(),
            units_per_logical_pixel: output.units_per_logical_pixel,
        })
        .collect();
    RendererSnapshot {
        characters,
        monitors,
        fps: rate.fps(),
    }
}
