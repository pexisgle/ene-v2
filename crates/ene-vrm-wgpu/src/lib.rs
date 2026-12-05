//! Headless VRM rendering with wgpu.
//!
//! The crate owns glTF/VRM loading, skinning, constraints, springs and the
//! wgpu pipelines that draw a prepared frame. Presenting that frame to a
//! window, and every desktop concern that comes with it, belongs to the
//! caller.
//!
//! The types in this module are the interface a host shares with the
//! renderer: [`CharacterConfig`] says what to draw, [`Output`] describes the
//! region it is drawn into, and [`Placement`] projects the animated mesh
//! through that region. [`FrameOutput`] carries what the renderer reports
//! back about a character.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![forbid(unsafe_code)]

pub mod asset;
pub mod character;
pub mod gpu;

use crate::asset::Bounds;
use glam::{Vec2, Vec3};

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
    pub key: u64,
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

/// Where and how large one character is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub origin: Vec2,
    pub scale: f32,
    pub depth: f32,
}

impl Placement {
    pub fn new(config: &CharacterConfig, outputs: &[Output], depth: f32) -> Option<Self> {
        let output = pick_output(config, outputs)?;
        let origin = config.position.map_or_else(
            || output.origin + output.size * output.avatar_anchor,
            |position| output.desktop_position(Vec2::from_array(position)),
        );
        Some(Self {
            origin,
            scale: 3.2 * config.size_percent * output.units_per_logical_pixel,
            depth,
        })
    }

    pub fn project(self, point: Vec3) -> Vec2 {
        self.origin + Vec2::new(point.x, -point.y) * self.scale
    }

    pub(crate) fn region(self, output: &Output, bounds: Bounds) -> Option<Rect> {
        output.clip(Rect {
            min: self.project(Vec3::new(bounds.min.x, bounds.max.y, 0.)),
            max: self.project(Vec3::new(bounds.max.x, bounds.min.y, 0.)),
        })
    }
}

/// The output `config` names, or the first one when it names none that exists.
pub fn pick_output<'a>(config: &CharacterConfig, outputs: &'a [Output]) -> Option<&'a Output> {
    outputs
        .iter()
        .find(|output| config.monitor.as_deref() == Some(output.name.as_str()))
        .or(outputs.first())
}

/// What a character should load and how it is drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct CharacterConfig {
    pub model: String,
    pub motion: Option<String>,
    pub playing: bool,
    pub looping: bool,
    pub monitor: Option<String>,
    /// Foot position in logical pixels from the monitor's top-left corner.
    pub position: Option<[f32; 2]>,
    /// 100 draws 1 m as 320 logical pixels.
    pub size_percent: f32,
}

impl Default for CharacterConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            motion: None,
            playing: true,
            looping: true,
            monitor: None,
            position: None,
            size_percent: 100.,
        }
    }
}

impl CharacterConfig {
    pub fn for_model(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::default()
        }
    }
}

/// A static glTF model shown with a character, such as a hat on its head.
#[derive(Clone, Debug, PartialEq)]
pub struct PropConfig {
    pub model: String,
    /// A VRM humanoid bone such as `head`; `None` follows the character's root.
    pub bone: Option<String>,
    /// Meters, in the bone's space.
    pub offset: [f32; 3],
    /// Degrees around X, then Y, then Z.
    pub rotation: [f32; 3],
    pub scale: f32,
}

impl PropConfig {
    pub(crate) fn transform(&self) -> glam::Mat4 {
        let [x, y, z] = self.rotation.map(f32::to_radians);
        glam::Mat4::from_scale_rotation_translation(
            Vec3::splat(self.scale),
            glam::Quat::from_euler(glam::EulerRot::XYZ, x, y, z),
            Vec3::from_array(self.offset),
        )
    }

    pub fn valid(&self) -> bool {
        self.scale.is_finite()
            && self.scale > 0.
            && self.scale <= 100.
            && self
                .offset
                .iter()
                .chain(&self.rotation)
                .all(|v| v.is_finite() && v.abs() <= 1e4)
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
    /// premultiplied color; `None` draws soft round dots.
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
        let finite =
            |values: &[f32], limit: f32| values.iter().all(|v| v.is_finite() && v.abs() <= limit);
        finite(&self.offset, 1e4)
            && finite(&self.direction, 1e4)
            && finite(&self.gravity, 1e3)
            && finite(&[self.speed], 1e3)
            && (0.0..=1000.).contains(&self.rate)
            && (0.0..=180.).contains(&self.spread)
            && (0.01..=30.).contains(&self.lifetime)
            && self.burst as usize <= character::MAX_PARTICLES
            && self
                .size
                .iter()
                .all(|v| v.is_finite() && (0.0..=10.).contains(v))
            && self
                .color
                .iter()
                .flatten()
                .all(|v| v.is_finite() && (0.0..=1.).contains(v))
            && self
                .shader
                .as_ref()
                .is_none_or(|shader| shader.len() <= 16 * 1024)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarStatus {
    Loading,
    Ready,
    Suspended,
    Error,
}

/// The part of a character a click can land on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchRegion {
    Head,
    Body,
}

/// What the renderer reports about one character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarEvent {
    State {
        character: String,
        status: AvatarStatus,
        expressions: Vec<String>,
    },
    Finished {
        character: String,
        /// The motion request that began this playback, when there was one.
        request_id: Option<u64>,
    },
    Head {
        character: String,
        position: [i32; 2],
    },
}

/// One entry of the output a character frame produced.
#[derive(Debug)]
pub enum FrameOutput {
    Ready,
    Reply { id: u64, accepted: bool },
    Event(AvatarEvent),
}

/// Preset motions that rest in place instead of gesturing, and loop while
/// they do.
pub const RESTING_MOTIONS: &[&str] = &[
    "idle-breath",
    "idle-sway",
    "idle-hands-behind",
    "music-groove",
    "perch-idle",
    "perch-kick",
];

/// Whether a motion keeps the character resting rather than gesturing.
pub fn is_resting_motion(path: &str) -> bool {
    std::path::Path::new(path).file_stem().is_some_and(|stem| {
        let stem = stem
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace('_', "-");
        RESTING_MOTIONS.contains(&stem.as_str()) || stem == "sleepy-nod"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_motions_are_recognized_by_their_normalized_stem() {
        assert!(is_resting_motion("vrma/Perch_Idle.vrma"));
        assert!(is_resting_motion("sleepy-nod.vrma"));
        assert!(!is_resting_motion("drag-held.vrma"));
        assert!(!is_resting_motion("gesture.vrma"));
    }

    #[test]
    fn a_placement_projects_world_space_onto_the_output() {
        let output = Output {
            key: 0,
            name: "primary".into(),
            origin: Vec2::new(0., 0.),
            size: Vec2::new(1920., 1080.),
            avatar_anchor: Vec2::new(0.75, 0.8),
            units_per_logical_pixel: 1.,
            buffer_scale: 2.,
        };
        let config = CharacterConfig {
            monitor: Some("primary".into()),
            position: Some([100., 200.]),
            ..CharacterConfig::for_model("avatar.vrm")
        };
        let placement = Placement::new(&config, std::slice::from_ref(&output), 0.5);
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
        let mut config = config;
        config.position = None;
        assert_eq!(
            Placement::new(&config, &[output], 0.).map(|placement| placement.origin),
            Some(Vec2::new(1440., 864.))
        );
    }
}
