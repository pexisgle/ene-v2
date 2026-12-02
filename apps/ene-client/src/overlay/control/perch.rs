//! Keeps a seated avatar on the top edge of a native window.

use super::Control;
use crate::overlay::{core::avatar::Event, desktop::pick_output};
use ene_platform_os::perch::ForegroundWindow;
use glam::Vec2;
use std::time::{Duration, Instant};

pub(crate) struct Perched {
    window: ForegroundWindow,
    offset: f32,
}

impl Control {
    /// Seats the character at `index` on the top edge of the window that owns
    /// the foreground, keeping the horizontal share of that edge it was placed on.
    pub(super) fn attach(&mut self, index: usize) -> bool {
        let actor = &self.characters[index];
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
        let key = actor.key;
        let left = left as f32;
        let width = (right as f32 - left).max(1.);
        let x = output.origin.x + position[0] * output.units_per_logical_pixel;
        self.perches.insert(
            key,
            Perched {
                window,
                offset: ((x - left) / width).clamp(0., 1.),
            },
        );
        true
    }

    /// Drops the perch of the character the pointer has grabbed, so carrying an
    /// avatar away no longer pulls it back to the window edge.
    pub(super) fn release_perch(&mut self) {
        let Some(key) = self.pointer.target() else {
            return;
        };
        if let Some(character) = self.forget_perch(key) {
            self.events.push(Event::PerchLost { character });
        }
    }

    pub(super) fn follow_perches(&mut self, now: Instant) {
        if self
            .last_perch
            .is_some_and(|stamp| now.duration_since(stamp) < Duration::from_millis(100))
        {
            return;
        }
        self.last_perch = Some(now);
        let perched: Vec<u64> = self.perches.keys().copied().collect();
        let mut lost = Vec::new();
        for key in perched {
            let Some(perch) = self.perches.get(&key) else {
                continue;
            };
            let Some([left, top, right, _]) = perch.window.bounds() else {
                lost.push(key);
                continue;
            };
            let point = Vec2::new(
                left as f32 + (right as f32 - left as f32) * perch.offset,
                top as f32,
            );
            let Some(output) = self
                .outputs
                .iter()
                .find(|output| output.bounds().contains(point))
            else {
                lost.push(key);
                continue;
            };
            let monitor = output.name.clone();
            let position = output.logical_position(point).to_array();
            if let Some(actor) = self.characters.iter_mut().find(|actor| actor.key == key) {
                actor.config.monitor = Some(monitor);
                actor.config.position = Some(position);
            }
        }
        for key in lost {
            let Some(character) = self.forget_perch(key) else {
                continue;
            };
            if let Some(actor) = self.characters.iter_mut().find(|actor| actor.key == key) {
                actor.config.position = None;
            }
            self.events.push(Event::PerchLost { character });
        }
    }

    /// Removes the seat held by `key`, naming the character that lost it.
    fn forget_perch(&mut self, key: u64) -> Option<String> {
        self.perches.remove(&key)?;
        self.characters
            .iter()
            .find(|actor| actor.key == key)
            .map(|actor| actor.id.clone())
    }
}
