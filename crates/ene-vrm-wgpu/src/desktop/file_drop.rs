//! Resolves a native file drop through the same hit regions as pointer input.

use super::HitRegions;
use crate::character::{AvatarState, Character, Notification};
use bevy::prelude::*;
use ene_client_core::avatar::AvatarEvent;
use std::path::PathBuf;

pub(crate) fn accept(world: &mut World, window: Entity, point: Vec2, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let Some(regions) = world.get::<HitRegions>(window) else {
        return;
    };
    let Some(character) = target(regions, point, |entity| world.get::<Character>(entity)) else {
        return;
    };
    let event = AvatarEvent::Files {
        character: character.id.clone(),
        paths,
    };
    world.write_message(Notification(event));
}

pub(crate) fn target<'a>(
    regions: &HitRegions,
    point: Vec2,
    character: impl Fn(Entity) -> Option<&'a Character>,
) -> Option<&'a Character> {
    regions
        .0
        .iter()
        .filter(|(_, rect)| rect.contains(point))
        .filter_map(|(entity, _)| character(*entity).map(|owner| (*entity, owner)))
        .filter(|(_, owner)| owner.state == AvatarState::Ready)
        .max_by_key(|(entity, _)| entity.to_bits())
        .map(|(_, owner)| owner)
}
