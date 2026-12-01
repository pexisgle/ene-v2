use crate::asset::{Clip, Pose};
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
    request: Option<u64>,
    weight: f32,
}

impl Playback {
    pub fn change(
        &mut self,
        clip: Option<Arc<Clip>>,
        looping: bool,
        request: Option<u64>,
        crossfade: bool,
    ) {
        if !crossfade || clip.is_none() {
            self.outgoing.clear();
            self.current = None;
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
            request,
            weight: f32::from(self.outgoing.is_empty()),
        });
    }

    #[cfg(test)]
    pub fn times(&self) -> Vec<f32> {
        self.outgoing
            .iter()
            .map(|fade| fade.clip.time)
            .chain(self.current.iter().map(|clip| clip.time))
            .collect()
    }

    pub fn advance(&mut self, dt: f32, looping: bool) -> Option<Option<u64>> {
        let mut outgoing = 0.;
        self.outgoing.retain_mut(|fade| {
            fade.elapsed += dt;
            let t = fade.elapsed / FADE;
            if t >= 1. {
                return false;
            }
            fade.clip.weight = fade.weight * (1. - t * t * (3. - 2. * t));
            outgoing += fade.clip.weight;
            fade.clip.advance(dt);
            true
        });
        let current = self.current.as_mut()?;
        if looping && !current.looping {
            current.finished = false;
        }
        current.looping = looping;
        current.weight = (1. - outgoing).max(0.);
        current.advance(dt).then_some(current.request)
    }

    pub fn pose(&self) -> Pose {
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
    use std::path::Path;

    #[test]
    fn replay_keeps_the_outgoing_poses_and_finishes_a_one_shot_once() {
        let clip = Arc::new(
            Clip::load(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/vrma/idle-breath.vrma"),
            )
            .unwrap(),
        );
        let mut playback = Playback::default();
        playback.change(Some(clip.clone()), true, Some(1), false);
        playback.advance(0.2, true);
        playback.change(Some(clip.clone()), false, Some(2), true);
        playback.advance(0.1, false);
        let times = playback.times();
        playback.change(Some(clip.clone()), false, Some(3), true);
        assert_eq!(playback.times(), [times[0], times[1], 0.]);
        playback.advance(0.31, false);
        assert_eq!(playback.times().len(), 1);
        assert_eq!(playback.advance(clip.duration, false), Some(Some(3)));
        assert_eq!(playback.advance(clip.duration, false), None);
    }
}
