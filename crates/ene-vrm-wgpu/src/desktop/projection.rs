//! Avatar head coordinates in the overlay's desktop space.

use crate::character::{AvatarState, Character, Notification};
use bevy::prelude::*;
use ene_client_core::avatar::AvatarEvent;
use ene_vrm::{HumanBoneName, Vrm};
use std::collections::HashMap;

pub(super) fn head(
    character: &Character,
    rigs: &Query<&Vrm>,
    transforms: &Query<&GlobalTransform>,
) -> Option<Vec2> {
    let rig = rigs.get(character.root?).ok()?;
    let bone = rig.bone(HumanBoneName::Head)?;
    let point = transforms.get(bone).ok()?.translation();
    point.is_finite().then_some(Vec2::new(point.x, -point.y))
}

pub(super) fn publish(
    characters: Query<(Entity, &Character)>,
    rigs: Query<&Vrm>,
    transforms: Query<&GlobalTransform>,
    mut positions: Local<HashMap<Entity, IVec2>>,
    mut events: MessageWriter<Notification>,
) {
    positions.retain(|entity, _| characters.contains(*entity));
    for (entity, character) in &characters {
        if character.state != AvatarState::Ready {
            positions.remove(&entity);
            continue;
        }
        let Some(point) = head(character, &rigs, &transforms) else {
            continue;
        };
        let point = point.round().as_ivec2();
        // Ignore small shifts from breathing or subpixel animation.
        if positions
            .get(&entity)
            .is_some_and(|old| (*old - point).abs().max_element() < 8)
        {
            continue;
        }
        positions.insert(entity, point);
        events.write(Notification(AvatarEvent::Head {
            character: character.id.clone(),
            position: point.to_array(),
        }));
    }
}
