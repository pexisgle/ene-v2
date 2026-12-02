//! Desktop placement and hit regions derived from the current animated meshes.

mod layout;
mod pointer;

pub(crate) use crate::overlay::core::avatar::{CharacterConfig as Config, Output, Placement, Rect};
pub(crate) use layout::Layout;
pub(crate) use pointer::{Action, Input, Pointer};

use ene_vrm_wgpu::character::{AvatarState, Character};
use glam::Vec2;

#[cfg(windows)]
pub(crate) fn pick_output<'a>(config: &Config, outputs: &'a [Output]) -> Option<&'a Output> {
    outputs
        .iter()
        .find(|output| config.monitor.as_deref() == Some(output.name.as_str()))
        .or(outputs.first())
}

#[derive(Default)]
pub(crate) struct HitRegions(pub Vec<(u64, Rect)>);

impl HitRegions {
    pub fn update(&mut self, output: &Output, characters: &[Character]) {
        self.0.clear();
        for character in characters
            .iter()
            .filter(|actor| actor.state == AvatarState::Ready)
        {
            if let Some(placement) = character.placement
                && let Some(head) = character.head()
                && let Some(footprint) = footprint(head, placement)
                && let Some(rect) = region(output, footprint)
            {
                self.0.push((character.key, rect));
            }
        }
    }

    #[cfg(any(windows, test))]
    pub fn contains(&self, point: Vec2) -> bool {
        self.0.iter().any(|(_, rect)| rect.contains(point))
    }

    pub fn target(&self, point: Vec2, characters: &[Character]) -> Option<u64> {
        self.0
            .iter()
            .filter(|(key, rect)| {
                rect.contains(point)
                    && characters
                        .iter()
                        .any(|actor| actor.key == *key && actor.state == AvatarState::Ready)
            })
            .map(|(key, _)| *key)
            .max()
    }
}

/// The column a standing character occupies between its head and its feet,
/// grown by half a metre of body on either side of the head-to-foot line.
fn footprint(head: Vec2, placement: Placement) -> Option<Rect> {
    let reach = 0.45 * placement.scale;
    let rect = Rect {
        min: Vec2::new(
            head.x.min(placement.origin.x) - reach,
            head.y - 0.15 * placement.scale,
        ),
        max: Vec2::new(head.x.max(placement.origin.x) + reach, placement.origin.y),
    };
    (rect.min.is_finite() && rect.max.is_finite() && rect.min.cmplt(rect.max).all()).then_some(rect)
}

/// Clamps one desktop-space footprint into the logical pixels of an output.
fn region(output: &Output, desktop: Rect) -> Option<Rect> {
    let padding = Vec2::splat(2.);
    let min = (output.logical_position(desktop.min) - padding).max(Vec2::ZERO);
    let max = (output.logical_position(desktop.max) + padding)
        .min(output.size / output.units_per_logical_pixel);
    (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some(Rect { min, max })
}
