//! The motion a character plays, and the ones fading out under it.

use crate::asset::{Clip, Pose};
use glam::FloatExt as _;
use std::sync::Arc;

const FADE: f32 = 0.3;

#[derive(Default)]
pub(super) struct Playback {
    current: Option<Playing>,
    outgoing: Vec<Fade>,
}

struct Fade {
    clip: Playing,
    weight: f32,
    elapsed: f32,
}

struct Playing {
    clip: Arc<Clip>,
    time: f32,
    looping: bool,
    finished: bool,
    weight: f32,
}

impl Playback {
    pub(super) fn change(&mut self, clip: Option<Arc<Clip>>, looping: bool, crossfade: bool) {
        if !crossfade || clip.is_none() {
            self.outgoing.clear();
        } else if let Some(current) = self.current.take()
            && current.weight > 0.
        {
            let weight = current.weight;
            self.outgoing.push(Fade {
                clip: current,
                weight,
                elapsed: 0.,
            });
        }
        self.current = clip.map(|clip| Playing {
            clip,
            time: 0.,
            looping,
            finished: false,
            weight: f32::from(self.outgoing.is_empty()),
        });
    }

    /// Moves on by `dt` seconds, and says whether the motion just ended.
    pub(super) fn advance(&mut self, dt: f32) -> bool {
        let mut outgoing = 0.;
        self.outgoing.retain_mut(|fade| {
            fade.elapsed += dt;
            if fade.elapsed >= FADE {
                return false;
            }
            fade.clip.weight = fade.weight * (1. - fade.elapsed.smoothstep(0., FADE));
            outgoing += fade.clip.weight;
            fade.clip.advance(dt);
            true
        });
        self.current.as_mut().is_some_and(|current| {
            current.weight = (1. - outgoing).max(0.);
            current.advance(dt)
        })
    }

    pub(super) fn pose(&self) -> Pose {
        // A single active clip has weight one against itself, so mixing would
        // only copy the sample into a second pose.
        if self.outgoing.is_empty() {
            return self
                .current
                .as_ref()
                .filter(|clip| clip.weight > 0.)
                .map_or_else(Pose::default, |clip| clip.clip.sample(clip.time));
        }
        let mut pose = Pose::default();
        let mut total = 0.;
        for clip in self
            .outgoing
            .iter()
            .map(|fade| &fade.clip)
            .chain(&self.current)
        {
            if clip.weight > 0. {
                total += clip.weight;
                pose.mix(clip.clip.sample(clip.time), clip.weight / total);
            }
        }
        pose
    }
}

impl Playing {
    fn advance(&mut self, dt: f32) -> bool {
        if self.finished {
            return false;
        }
        let duration = self.clip.duration;
        let time = self.time + dt;
        if self.looping {
            self.time = if duration > 0. { time % duration } else { 0. };
            return false;
        }
        self.time = time.min(duration);
        self.finished = time >= duration;
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::assets;

    fn idle() -> Arc<Clip> {
        Arc::new(Clip::load(&assets().join("motions").join("idle-breath.vrma")).unwrap())
    }

    /// How far each motion is, those that fade out first.
    fn times(playback: &Playback) -> Vec<f32> {
        let fading = playback.outgoing.iter().map(|fade| fade.clip.time);
        fading
            .chain(playback.current.iter().map(|clip| clip.time))
            .collect()
    }

    #[test]
    fn replay_keeps_the_outgoing_poses_and_finishes_a_one_shot_once() {
        let clip = idle();
        let mut playback = Playback::default();
        playback.change(Some(clip.clone()), true, false);
        playback.advance(0.2);
        playback.change(Some(clip.clone()), false, true);
        playback.advance(0.1);
        let before = times(&playback);
        playback.change(Some(clip.clone()), false, true);
        assert_eq!(times(&playback), [before[0], before[1], 0.]);
        playback.advance(0.31);
        assert_eq!(times(&playback).len(), 1);
        assert!(playback.advance(clip.duration));
        assert!(!playback.advance(clip.duration));
    }

    #[test]
    fn a_single_active_clip_poses_exactly_like_its_sample() {
        let clip = idle();
        let mut playback = Playback::default();
        playback.change(Some(clip.clone()), true, false);
        assert!(!playback.advance(0.2));
        let time = times(&playback)[0];
        let expected = clip.sample(time);
        let pose = playback.pose();
        assert_eq!(pose.rotations, expected.rotations);
        assert_eq!(pose.expressions, expected.expressions);
        assert_eq!(pose.hips, expected.hips);
        assert_eq!(pose.gaze, expected.gaze);
    }
}
