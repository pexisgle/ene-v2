//! Desktop placement and hit regions derived from the current animated meshes.

mod layout;
mod pointer;

pub(crate) use layout::Layout;
pub(crate) use pointer::{Action, Input, Pointer};

use crate::{
    asset::Bounds,
    character::{AvatarState, Character, Config},
};
use glam::{Vec2, Vec3};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Output {
    pub key: u64,
    pub name: String,
    pub origin: Vec2,
    pub size: Vec2,
    pub units_per_logical_pixel: f32,
    pub buffer_scale: f32,
}

impl Output {
    pub fn bounds(&self) -> Rect {
        Rect {
            min: self.origin,
            max: self.origin + self.size,
        }
    }

    pub fn desktop_position(&self, local: Vec2) -> Vec2 {
        self.origin + local * self.units_per_logical_pixel
    }

    pub fn logical_position(&self, desktop: Vec2) -> Vec2 {
        (desktop - self.origin) / self.units_per_logical_pixel
    }

    pub fn buffer_size(&self) -> Option<[u32; 2]> {
        let size = (self.size * self.buffer_scale).round();
        size.cmpgt(Vec2::ZERO)
            .all()
            .then_some([size.x as u32, size.y as u32])
    }
}

pub(crate) fn pick_output<'a>(config: &Config, outputs: &'a [Output]) -> Option<&'a Output> {
    outputs
        .iter()
        .find(|output| config.monitor.as_deref() == Some(output.name.as_str()))
        .or(outputs.first())
}

pub(crate) fn resolved_position(config: &Config, output: Option<&Output>) -> Option<Vec2> {
    config.position.map(Vec2::from_array).or_else(|| {
        output.map(|output| output.size / output.units_per_logical_pixel * Vec2::new(0.5, 0.8))
    })
}

#[derive(Clone, Copy)]
pub(crate) struct Placement {
    pub origin: Vec2,
    pub scale: f32,
    pub depth: f32,
}

impl Placement {
    pub fn new(config: &Config, outputs: &[Output], depth: f32) -> Option<Self> {
        let output = pick_output(config, outputs)?;
        let origin = output.desktop_position(resolved_position(config, Some(output))?);
        Some(Self {
            origin,
            scale: 3.2 * config.size_percent * output.units_per_logical_pixel,
            depth,
        })
    }

    pub fn project(self, point: Vec3) -> Vec2 {
        self.origin + Vec2::new(point.x, -point.y) * self.scale
    }

    pub fn region(self, output: &Output, bounds: Bounds) -> Option<Rect> {
        let padding = Vec2::splat(2.);
        let min =
            (output.logical_position(self.project(Vec3::new(bounds.min.x, bounds.max.y, 0.)))
                - padding)
                .max(Vec2::ZERO);
        let max =
            (output.logical_position(self.project(Vec3::new(bounds.max.x, bounds.min.y, 0.)))
                + padding)
                .min(output.size / output.units_per_logical_pixel);
        (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some(Rect { min, max })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub min: Vec2,
    pub max: Vec2,
}

impl Rect {
    pub fn contains(self, point: Vec2) -> bool {
        point.cmpge(self.min).all() && point.cmple(self.max).all()
    }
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
                && let Some(avatar) = &character.avatar
            {
                self.0.extend(avatar.bounds.iter().filter_map(|&bounds| {
                    placement
                        .region(output, bounds)
                        .map(|rect| (character.key, rect))
                }));
            }
        }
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

    #[cfg(any(windows, test))]
    pub fn contains_cell(&self, logical_size: Vec2, point: Vec2) -> bool {
        let exact = || self.0.iter().any(|(_, rect)| rect.contains(point));
        if !logical_size.is_finite() || !logical_size.cmpgt(Vec2::ZERO).all() {
            return exact();
        }
        let cell = (point / 4.).floor();
        let limit = (logical_size / 4.)
            .ceil()
            .clamp(Vec2::ONE, Vec2::splat(4096.));
        let mut occupied = false;
        for (_, rect) in &self.0 {
            let start = (rect.min / 4.).floor().clamp(Vec2::ZERO, limit);
            let end = (rect.max / 4.).ceil().clamp(Vec2::ZERO, limit);
            if start.cmplt(end).all() {
                occupied = true;
                if cell.cmpge(start).all() && cell.cmplt(end).all() {
                    return true;
                }
            }
        }
        !occupied && exact()
    }
}
