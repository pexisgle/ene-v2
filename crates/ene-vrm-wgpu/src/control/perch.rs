//! Keeps a seated avatar on the top edge of a native window.

use super::Control;
use crate::desktop::pick_output;
use ene_client_core::avatar::{AvatarEvent, FrameOutput};
use ene_platform_os::perch::ForegroundWindow;
use glam::Vec2;
use std::time::{Duration, Instant};

pub(crate) struct Perched {
    window: ForegroundWindow,
    offset: f32,
}

impl Control {
    pub(super) fn attach(&mut self, index: usize) -> bool {
        let actor = &mut self.characters[index];
        let Some(window) = ForegroundWindow::current() else {
            return false;
        };
        let Some([left, _, right, _]) = window.bounds() else {
            return false;
        };
        let Some(output) = pick_output(&actor.config, &self.outputs) else {
            return false;
        };
        let Some(position) = actor.config.position else {
            return false;
        };
        let left = left as f32;
        let width = (right as f32 - left).max(1.);
        let x = output.origin.x + position[0] * output.units_per_logical_pixel;
        actor.perch = Some(Perched {
            window,
            offset: ((x - left) / width).clamp(0., 1.),
        });
        true
    }

    pub(super) fn follow_perches(&mut self, now: Instant) {
        if self
            .last_perch
            .is_some_and(|stamp| now.duration_since(stamp) < Duration::from_millis(100))
        {
            return;
        }
        self.last_perch = Some(now);
        for avatar in &mut self.characters {
            let Some(perch) = &avatar.perch else {
                continue;
            };
            if let Some([left, top, right, _]) = perch.window.bounds() {
                let position = Vec2::new(
                    left as f32 + (right as f32 - left as f32) * perch.offset,
                    top as f32,
                );
                if let Some(output) = self
                    .outputs
                    .iter()
                    .find(|output| output.bounds().contains(position))
                {
                    avatar.config.monitor = Some(output.name.clone());
                    avatar.config.position = Some(output.logical_position(position).to_array());
                    continue;
                }
            }
            avatar.config.position = None;
            avatar.perch = None;
            self.events.push(FrameOutput::Event(AvatarEvent::PerchLost {
                character: avatar.id.clone(),
            }));
        }
    }
}
