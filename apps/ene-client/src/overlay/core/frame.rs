//! The latest audio and activity state sampled by each render frame.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

#[derive(Debug, Default)]
pub struct AvatarFrameState {
    companion: RwLock<String>,
    amplitude: Arc<AtomicU32>,
    active: AtomicBool,
    locked: AtomicBool,
}

impl AvatarFrameState {
    pub fn set_speaker(&self, companion: &str) {
        let mut speaker = self
            .companion
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.amplitude.store(0, Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
        speaker.clear();
        speaker.push_str(companion);
    }

    /// Called by the audio callback. It never takes the speaker lock.
    pub fn set_amplitude(&self, rms: f32) {
        let rms = if rms.is_finite() {
            rms.clamp(0., 1.)
        } else {
            0.
        };
        self.amplitude.store(rms.to_bits(), Ordering::Relaxed);
    }

    pub fn meter(&self) -> Arc<AtomicU32> {
        self.amplitude.clone()
    }

    pub fn set_playing(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    pub fn playing(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Locks the avatar's frame where the screen lock was noticed; only Linux
    /// watches the screen lock, and only a test drives it elsewhere.
    #[cfg(any(test, target_os = "linux"))]
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::Relaxed);
    }

    pub fn locked(&self) -> bool {
        self.locked.load(Ordering::Relaxed)
    }

    pub fn amplitude(&self) -> f32 {
        f32::from_bits(self.amplitude.load(Ordering::Relaxed))
    }

    pub fn speaking<R>(&self, sample: impl FnOnce(&str, f32) -> R) -> R {
        let speaker = self
            .companion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sample(&speaker, self.amplitude())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_speakers_clears_the_previous_amplitude() {
        let frame = AvatarFrameState::default();
        frame.set_speaker("a");
        frame.set_amplitude(0.75);
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("a", 0.75)));
        frame.set_speaker("b");
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("b", 0.)));
    }
}
