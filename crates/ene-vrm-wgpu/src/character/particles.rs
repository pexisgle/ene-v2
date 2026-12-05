//! Particles that stream from a point on a character. They are simulated on
//! the CPU in the character's model space and drawn as camera-facing quads.
use crate::{
    EmitterConfig,
    gpu::{GpuParticles, Graphics, ParticleInstance},
};
use glam::{Mat4, Vec3};

/// At most this many emitters per character.
pub const MAX_EMITTERS: usize = 16;
/// At most this many live particles per emitter.
pub const MAX_PARTICLES: usize = 512;

#[derive(Clone, Copy, Debug)]
struct Particle {
    position: Vec3,
    velocity: Vec3,
    /// 0 at birth, 1 at death.
    age: f32,
    seed: f32,
}

pub struct Emitter {
    pub id: String,
    pub config: EmitterConfig,
    particles: Vec<Particle>,
    /// Particles owed by `rate` that have not been released yet.
    owed: f32,
    started: bool,
    random: u32,
    pub(crate) instances: Vec<ParticleInstance>,
    pub(crate) gpu: Option<GpuParticles>,
}

impl std::fmt::Debug for Emitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Emitter")
            .field("id", &self.id)
            .field("particles", &self.particles.len())
            .finish_non_exhaustive()
    }
}

impl Emitter {
    pub(super) fn new(id: String, config: EmitterConfig) -> Self {
        let random = id.bytes().fold(0x9e37_79b9_u32, |hash, byte| {
            hash.rotate_left(5) ^ u32::from(byte)
        }) | 1;
        Self {
            id,
            config,
            particles: Vec::new(),
            owed: 0.,
            started: false,
            random,
            instances: Vec::new(),
            gpu: None,
        }
    }

    /// A number in 0..1 from a xorshift generator.
    fn next(&mut self) -> f32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        (self.random >> 8) as f32 / (1 << 24) as f32
    }

    fn emit(&mut self, count: usize, origin: Vec3, direction: Vec3) {
        let room = MAX_PARTICLES.saturating_sub(self.particles.len());
        let (side, up) = direction.any_orthonormal_pair();
        let cos_spread = self.config.spread.to_radians().cos();
        for _ in 0..count.min(room) {
            let cos = 1. - self.next() * (1. - cos_spread);
            let sin = (1. - cos * cos).max(0.).sqrt();
            let turn = self.next() * std::f32::consts::TAU;
            let heading = direction * cos + (side * turn.cos() + up * turn.sin()) * sin;
            let seed = self.next();
            self.particles.push(Particle {
                position: origin,
                velocity: heading * self.config.speed,
                age: 0.,
                seed,
            });
        }
    }

    /// Advances the particles by `dt` seconds with the emitter on `bone`, a
    /// matrix in the character's model space, and uploads them.
    pub(super) fn update(&mut self, dt: f32, bone: Mat4, gpu: Option<&Graphics>) {
        let dt = dt.clamp(0., 0.1);
        let config = &self.config;
        let origin = bone.transform_point3(Vec3::from_array(config.offset));
        let direction = bone
            .transform_vector3(Vec3::from_array(config.direction))
            .try_normalize()
            .unwrap_or(Vec3::Y);
        let gravity = Vec3::from_array(config.gravity);
        let step = dt / config.lifetime;
        for particle in &mut self.particles {
            particle.age += step;
            particle.velocity += gravity * dt;
            particle.position += particle.velocity * dt;
        }
        self.particles.retain(|particle| particle.age < 1.);
        if !self.started {
            self.started = true;
            self.emit(self.config.burst as usize, origin, direction);
        }
        self.owed += self.config.rate * dt;
        let due = self.owed.floor();
        self.owed -= due;
        self.emit(due as usize, origin, direction);

        let [size_start, size_end] = self.config.size;
        let [color_start, color_end] = self.config.color.map(glam::Vec4::from_array);
        self.instances.clear();
        self.instances
            .extend(self.particles.iter().map(|particle| ParticleInstance {
                position: particle.position.to_array(),
                size: size_start + (size_end - size_start) * particle.age,
                color: color_start.lerp(color_end, particle.age).to_array(),
                age: particle.age,
                seed: particle.seed,
                _padding: [0.; 2],
            }));
        if let Some(gpu) = gpu {
            self.gpu
                .get_or_insert_with(|| GpuParticles::new(gpu))
                .write(&gpu.queue, &self.instances);
        }
    }

    pub fn live(&self) -> usize {
        self.particles.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn particles_burst_flow_fall_and_expire() {
        let mut emitter = Emitter::new(
            "party/1".into(),
            EmitterConfig {
                rate: 10.,
                burst: 5,
                lifetime: 0.45,
                speed: 0.,
                gravity: [0., -1., 0.],
                ..EmitterConfig::default()
            },
        );
        let bone = Mat4::from_translation(Vec3::new(0., 1.5, 0.));
        emitter.update(0.1, bone, None);
        assert_eq!(emitter.live(), 6, "the burst and one particle owed by rate");
        assert!(emitter.instances.iter().all(|i| i.position[1] <= 1.5));
        for _ in 0..4 {
            emitter.update(0.1, bone, None);
        }
        assert!(emitter.instances.iter().any(|i| i.position[1] < 1.5));
        // A particle lives under half a second, so the burst is gone and
        // only the steady flow of ten a second is left.
        emitter.update(0.1, bone, None);
        assert_eq!(emitter.live(), 5);
    }

    #[test]
    fn an_emitter_never_holds_more_than_its_limit() {
        let mut emitter = Emitter::new(
            "party/2".into(),
            EmitterConfig {
                rate: 1000.,
                burst: MAX_PARTICLES as u32,
                lifetime: 30.,
                ..EmitterConfig::default()
            },
        );
        for _ in 0..10 {
            emitter.update(0.1, Mat4::IDENTITY, None);
        }
        assert_eq!(emitter.live(), MAX_PARTICLES);
    }
}
