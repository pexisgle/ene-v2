//! Headless VRM rendering with wgpu.
//!
//! The crate owns glTF/VRM loading, skinning, constraints, springs and the
//! wgpu pipelines that draw a prepared frame. Presenting that frame to a
//! window, and every desktop concern that comes with it, belongs to the
//! caller.
//!
//! The types in this module are the interface a host shares with the
//! renderer: [`Output`] describes a region characters are drawn into, [`Place`]
//! and [`Placement`] where in it one stands, and [`Motion`] and [`Attachment`]
//! what it does and wears. A [`Character`](character::Character) is told these
//! and read for what became of them.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![forbid(unsafe_code)]

mod asset;
pub mod character;
pub mod gpu;
#[cfg(test)]
mod testing;

use crate::asset::Bounds;
use glam::{Vec2, Vec3};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A logical-pixel rectangle, used for the pixels a character occupies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub min: Vec2,
    pub max: Vec2,
}

impl Rect {
    pub fn contains(self, point: Vec2) -> bool {
        point.cmpge(self.min).all() && point.cmple(self.max).all()
    }
}

/// The region of the desktop one character frame is drawn into.
///
/// Positions are world units along the x axis and pixels along the y axis,
/// which is why the conversion to logical pixels goes through
/// [`Output::units_per_logical_pixel`].
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub origin: Vec2,
    pub size: Vec2,
    /// Default foot position as a fraction of this output's width and height.
    pub avatar_anchor: Vec2,
    pub units_per_logical_pixel: f32,
    pub buffer_scale: f32,
}

impl Output {
    pub const CENTERED_AVATAR_ANCHOR: Vec2 = Vec2::new(0.5, 0.8);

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

    /// Clamps a desktop-space rectangle, padded by two pixels, into this
    /// output's logical pixels.
    pub fn clip(&self, desktop: Rect) -> Option<Rect> {
        let padding = Vec2::splat(2.);
        let min = (self.logical_position(desktop.min) - padding).max(Vec2::ZERO);
        let max = (self.logical_position(desktop.max) + padding)
            .min(self.size / self.units_per_logical_pixel);
        (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some(Rect { min, max })
    }

    pub fn buffer_size(&self) -> Option<[u32; 2]> {
        let size = (self.size * self.buffer_scale).round();
        size.cmpgt(Vec2::ZERO)
            .all()
            .then_some([size.x as u32, size.y as u32])
    }
}

/// Where a character stands.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// The output it stands on, or the first one when none has this name.
    pub output: Option<String>,
    /// Foot position in logical pixels from the output's top-left corner, or
    /// `None` for where the output puts characters by itself.
    pub position: Option<[f32; 2]>,
}

impl Place {
    pub fn on<'a>(&self, outputs: &'a [Output]) -> Option<&'a Output> {
        outputs
            .iter()
            .find(|output| self.output.as_deref() == Some(output.name.as_str()))
            .or(outputs.first())
    }
}

/// Where and how large one character is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub origin: Vec2,
    pub scale: f32,
    pub depth: f32,
}

impl Placement {
    /// At a `size` of 100, 1 m is drawn as 320 logical pixels.
    pub fn new(place: &Place, size: f32, outputs: &[Output], depth: f32) -> Option<Self> {
        let output = place.on(outputs)?;
        let origin = place.position.map_or_else(
            || output.origin + output.size * output.avatar_anchor,
            |position| output.desktop_position(Vec2::from_array(position)),
        );
        Some(Self {
            origin,
            scale: 3.2 * size * output.units_per_logical_pixel,
            depth,
        })
    }

    pub(crate) fn project(self, point: Vec3) -> Vec2 {
        self.origin + Vec2::new(point.x, -point.y) * self.scale
    }

    pub(crate) fn region(self, output: &Output, bounds: Bounds) -> Option<Rect> {
        output.clip(Rect {
            min: self.project(Vec3::new(bounds.min.x, bounds.max.y, 0.)),
            max: self.project(Vec3::new(bounds.max.x, bounds.min.y, 0.)),
        })
    }
}

/// A motion clip and how a character plays it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Motion {
    pub path: PathBuf,
    pub looping: bool,
    /// The motion keeps the character at rest rather than gesturing.
    pub resting: bool,
}

/// Something shown with a character.
#[derive(Clone, Debug, PartialEq)]
pub enum Attachment {
    Prop(PropConfig),
    Emitter(EmitterConfig),
}

/// A static glTF model shown with a character, such as a hat on its head.
#[derive(Clone, Debug, PartialEq)]
pub struct PropConfig {
    pub model: PathBuf,
    /// A VRM humanoid bone such as `head`; `None` follows the character's root.
    pub bone: Option<String>,
    /// Meters, in the bone's space.
    pub offset: [f32; 3],
    /// Degrees around X, then Y, then Z.
    pub rotation: [f32; 3],
    pub scale: f32,
    /// Degrees per second the model turns around its own X, Y and Z axes.
    pub spin: [f32; 3],
}

impl PropConfig {
    pub(crate) fn rotation(&self) -> glam::Quat {
        let [x, y, z] = self.rotation.map(f32::to_radians);
        glam::Quat::from_euler(glam::EulerRot::XYZ, x, y, z)
    }

    pub fn valid(&self) -> bool {
        // No range holds what is not a number, or without end.
        self.scale > 0.
            && self.scale <= 100.
            && [self.offset, self.rotation, self.spin]
                .iter()
                .flatten()
                .all(|v| v.abs() <= 1e4)
    }
}

/// Particles that stream from a point on a character, such as sparkles
/// around its hand. Colors are straight-alpha RGBA in 0..=1.
#[derive(Clone, Debug, PartialEq)]
pub struct EmitterConfig {
    /// A VRM humanoid bone such as `head`; `None` follows the character's root.
    pub bone: Option<String>,
    /// Meters, in the bone's space.
    pub offset: [f32; 3],
    /// Particles per second while the emitter exists.
    pub rate: f32,
    /// Particles released at once when the emitter starts.
    pub burst: u32,
    /// Seconds each particle lives.
    pub lifetime: f32,
    /// Meters per second along `direction`.
    pub speed: f32,
    pub direction: [f32; 3],
    /// Degrees the start direction may stray from `direction`.
    pub spread: f32,
    /// Meters per second squared.
    pub gravity: [f32; 3],
    /// Diameter in meters at birth and at death.
    pub size: [f32; 2],
    /// Color at birth and at death.
    pub color: [[f32; 4]; 2],
    /// WGSL that defines `fn shade(p: Particle) -> vec4f`, returning
    /// straight-alpha color; `None` draws soft round dots.
    pub shader: Option<String>,
}

impl Default for EmitterConfig {
    fn default() -> Self {
        Self {
            bone: None,
            offset: [0.; 3],
            rate: 20.,
            burst: 0,
            lifetime: 1.,
            speed: 0.3,
            direction: [0., 1., 0.],
            spread: 30.,
            gravity: [0.; 3],
            size: [0.03, 0.],
            color: [[1.; 4], [1., 1., 1., 0.]],
            shader: None,
        }
    }
}

impl EmitterConfig {
    pub fn valid(&self) -> bool {
        let within = |values: &[f32], limit: f32| values.iter().all(|v| v.abs() <= limit);
        within(&self.offset, 1e4)
            && within(&self.direction, 1e4)
            && within(&self.gravity, 1e3)
            && within(&[self.speed], 1e3)
            && (0.0..=1000.).contains(&self.rate)
            && (0.0..=180.).contains(&self.spread)
            && (0.01..=30.).contains(&self.lifetime)
            && self.burst as usize <= character::MAX_PARTICLES
            && self.size.iter().all(|v| (0.0..=10.).contains(v))
            && self.color.iter().flatten().all(|v| (0.0..=1.).contains(v))
            && self
                .shader
                .as_ref()
                .is_none_or(|shader| shader.len() <= 16 * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placement_projects_world_space_onto_the_output() {
        let output = Output {
            name: "primary".into(),
            origin: Vec2::new(0., 0.),
            size: Vec2::new(1920., 1080.),
            avatar_anchor: Vec2::new(0.75, 0.8),
            units_per_logical_pixel: 1.,
            buffer_scale: 2.,
        };
        let mut place = Place {
            output: Some("primary".into()),
            position: Some([100., 200.]),
        };
        let placement = Placement::new(&place, 100., std::slice::from_ref(&output), 0.5);
        assert_eq!(
            placement,
            Some(Placement {
                origin: Vec2::new(100., 200.),
                scale: 320.,
                depth: 0.5,
            })
        );
        // The mesh is y-up and the desktop is y-down.
        assert_eq!(
            placement.map(|placement| placement.project(Vec3::new(1., 1., 0.))),
            Some(Vec2::new(420., -120.))
        );
        assert_eq!(output.buffer_size(), Some([3840, 2160]));
        place.position = None;
        assert_eq!(
            Placement::new(&place, 100., &[output], 0.).map(|placement| placement.origin),
            Some(Vec2::new(1440., 864.))
        );
    }
}
