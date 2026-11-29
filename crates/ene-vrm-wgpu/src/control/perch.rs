//! Keeps a seated avatar on the top edge of a native window.

use crate::{
    character::{Character, Notification},
    desktop::Output,
};
use bevy::prelude::*;
use ene_client_core::avatar::AvatarEvent;
use ene_platform_os::perch::ForegroundWindow;
use std::time::{Duration, Instant};

#[derive(Component)]
pub(crate) struct Perched {
    window: ForegroundWindow,
    offset: f32,
}

pub(super) fn attach(world: &mut World, entity: Entity) -> Option<()> {
    let window = ForegroundWindow::current()?;
    let [left, _, right, _] = window.bounds()?;
    let mut outputs = world.query::<&Output>();
    let actor = world.get::<Character>(entity)?;
    let output = crate::desktop::pick_output(&actor.config, outputs.iter(world))?;
    let position = actor.config.position?;
    let left = left as f32;
    let width = (right as f32 - left).max(1.);
    let x = output.origin.x + position[0] * output.units_per_logical_pixel;
    let offset = ((x - left) / width).clamp(0., 1.);
    world.entity_mut(entity).insert(Perched { window, offset });
    Some(())
}

pub(crate) fn follow(
    mut previous: Local<Option<Instant>>,
    outputs: Query<&Output>,
    mut actors: Query<(Entity, &mut Character, &Perched)>,
    mut notifications: MessageWriter<Notification>,
    mut commands: Commands,
) {
    let now = Instant::now();
    if previous.is_some_and(|stamp| now.duration_since(stamp) < Duration::from_millis(100)) {
        return;
    }
    *previous = Some(now);
    for (entity, mut avatar, perch) in &mut actors {
        if let Some(position) = edge_position(perch)
            && let Some(output) = outputs
                .iter()
                .find(|output| crate::desktop::bounds(output).contains(position))
        {
            let point = (position - output.origin) / output.units_per_logical_pixel;
            avatar.config.monitor = Some(output.name.clone());
            avatar.config.position = Some(point.to_array());
        } else {
            avatar.config.position = None;
            commands.entity(entity).remove::<Perched>();
            notifications.write(Notification(AvatarEvent::PerchLost {
                character: avatar.id.clone(),
            }));
        }
    }
}

fn edge_position(perch: &Perched) -> Option<Vec2> {
    let [left, top, right, _] = perch.window.bounds()?;
    let x = left as f32 + (right as f32 - left as f32) * perch.offset;
    Some(Vec2::new(x, top as f32))
}
