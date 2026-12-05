//! Applies local and host motion priorities to the overlay command stream.

use crate::{
    motions::{Catalog, Clip, Role},
    overlay::core::{
        avatar::{Command, Request},
        behavior::{Activity, BehaviorArbiter, Motion, Selection},
    },
};
use std::{collections::HashMap, path::Path};

#[derive(Default)]
pub(crate) struct Behaviors {
    companions: HashMap<String, BehaviorArbiter>,
    selected: String,
    activity: Activity,
    assets: Assets,
}

/// The clip each app state plays, from the motion catalog's roles.
#[derive(Default)]
struct Assets {
    idle: Option<Clip>,
    drag: Option<Clip>,
    listening: Option<Clip>,
    thinking: Option<Clip>,
    offline: Option<Clip>,
    head_pat: Option<Clip>,
    tap: Option<Clip>,
}

impl Behaviors {
    pub(crate) fn new(root: &Path) -> Self {
        let catalog = Catalog::load(root);
        Self {
            assets: Assets {
                idle: catalog.role(Role::Idle),
                drag: catalog.role(Role::Drag),
                listening: catalog.role(Role::Listening),
                thinking: catalog.role(Role::Thinking),
                offline: catalog.role(Role::Offline),
                head_pat: catalog.role(Role::HeadPat),
                tap: catalog.role(Role::Tap),
            },
            ..Self::default()
        }
    }

    pub(crate) fn drag_target<'a>(&self, command: &'a Command) -> Option<&'a str> {
        let Command::Motion { character, .. } = command else {
            return None;
        };
        self.companions
            .get(character)
            .is_some_and(|behavior| matches!(behavior.select(), Selection::Dragging))
            .then_some(character)
    }

    pub(crate) fn record(&mut self, request: &Request) {
        let Some(id) = request.id else { return };
        match &request.command {
            Command::Add { character, config }
            | Command::Update {
                character, config, ..
            } => {
                let behavior = self.companions.entry(character.clone()).or_default();
                if let Some(motion) = &config.motion {
                    behavior.set_base(Some(motion.clone()));
                }
            }
            Command::Motion {
                character,
                motion,
                looping,
                resting,
            } => {
                let behavior = self.companions.entry(character.clone()).or_default();
                // A looping rest becomes the posture the companion returns to.
                if *looping
                    && *resting
                    && let Some(path) = motion
                {
                    behavior.set_base(Some(path.clone()));
                    behavior.clear_host();
                } else {
                    behavior.apply_host(
                        id,
                        Motion {
                            path: motion.clone(),
                            looping: *looping,
                            resting: *resting,
                        },
                    );
                }
            }
            Command::Remove { character } => {
                self.companions.remove(character);
            }
            _ => {}
        }
    }

    pub(crate) fn finish(&mut self, character: &str, id: u64) -> Option<Request> {
        let behavior = self.companions.get_mut(character)?;
        behavior
            .finish_host(id)
            .then(|| request(character, behavior.select(), &self.assets))
    }

    pub(crate) fn rejected(&mut self, id: u64) -> Option<Request> {
        for (character, behavior) in &mut self.companions {
            if behavior.finish_host(id) {
                return Some(request(character, behavior.select(), &self.assets));
            }
        }
        None
    }

    pub(crate) fn drag(&mut self, character: &str, active: bool) -> Option<Request> {
        let behavior = self.companions.get_mut(character)?;
        behavior
            .set_dragging(active)
            .then(|| request(character, behavior.select(), &self.assets))
    }

    pub(crate) fn activity(&mut self, character: String, activity: Activity) -> Vec<Request> {
        let mut requests = Vec::new();
        if self.selected != character
            && let Some(previous) = self.companions.get_mut(&self.selected)
            && previous.set_activity(Activity::Idle)
        {
            requests.push(request(&self.selected, previous.select(), &self.assets));
        }
        self.selected = character;
        self.activity = activity;
        if let Some(current) = self.companions.get_mut(&self.selected)
            && current.set_activity(activity)
        {
            requests.push(request(&self.selected, current.select(), &self.assets));
        }
        requests
    }

    pub(crate) fn touch(&mut self, character: &str, head: bool, id: u64) -> Option<Request> {
        let behavior = self.companions.get_mut(character)?;
        if matches!(
            behavior.select(),
            Selection::Dragging | Selection::Host { .. }
        ) {
            return None;
        }
        let clip = if head {
            &self.assets.head_pat
        } else {
            &self.assets.tap
        };
        let clip = clip.as_ref()?;
        behavior.apply_host(
            id,
            Motion {
                path: Some(clip.path.clone()),
                looping: false,
                resting: clip.resting,
            },
        );
        Some(request(character, behavior.select(), &self.assets))
    }

    pub(crate) fn perch_lost(&mut self, character: &str) -> Option<Request> {
        let behavior = self.companions.get_mut(character)?;
        behavior.set_base(None);
        let selected = behavior.select();
        (!matches!(selected, Selection::Dragging | Selection::Host { .. }))
            .then(|| request(character, selected, &self.assets))
    }

    pub(crate) fn ready(&mut self, character: &str) -> Option<Request> {
        if character != self.selected {
            return None;
        }
        let behavior = self.companions.get_mut(character)?;
        behavior
            .set_activity(self.activity)
            .then(|| request(character, behavior.select(), &self.assets))
    }
}

fn request(character: &str, selected: Selection<'_>, assets: &Assets) -> Request {
    let clip = |clip: &Option<Clip>| {
        let clip = clip.as_ref().or(assets.idle.as_ref());
        (
            clip.map(|clip| clip.path.clone()),
            clip.is_some_and(|clip| clip.resting),
        )
    };
    let (id, (motion, resting), looping) = match selected {
        Selection::Dragging => (None, clip(&assets.drag), true),
        Selection::Host { id, motion } => (
            Some(id),
            (motion.path.clone(), motion.resting),
            motion.looping,
        ),
        Selection::Activity(activity) => {
            let motion = match activity {
                Activity::Idle => &assets.idle,
                Activity::Listening => &assets.listening,
                Activity::Thinking | Activity::Approval => &assets.thinking,
                Activity::Offline => &assets.offline,
            };
            (None, clip(motion), true)
        }
        // A base is only ever a looping rest, or the motion a model loaded with.
        Selection::Base(Some(base)) => (None, (Some(base.to_owned()), true), true),
        Selection::Base(None) => (None, clip(&None), true),
    };
    Request {
        id,
        command: Command::Motion {
            character: character.into(),
            motion,
            looping,
            resting,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gesture_returns_to_the_seated_posture_and_ignores_stale_completion() {
        let mut behavior = Behaviors::default();
        for (id, path, looping) in [(1, "perch-idle.vrma", true), (2, "wave.vrma", false)] {
            behavior.record(&Request {
                id: Some(id),
                command: Command::Motion {
                    character: "ene".into(),
                    motion: Some(path.into()),
                    looping,
                    resting: looping,
                },
            });
        }
        assert!(behavior.finish("ene", 1).is_none());
        let restored = behavior.finish("ene", 2).expect("restore the posture");
        assert!(matches!(restored.command,
            Command::Motion { motion: Some(path), looping: true, .. } if path == "perch-idle.vrma"
        ));
    }

    #[test]
    fn a_looping_gesture_plays_as_a_host_motion_rather_than_a_posture() {
        let mut behavior = Behaviors::default();
        behavior.record(&Request {
            id: Some(1),
            command: Command::Motion {
                character: "ene".into(),
                motion: Some("drag-held.vrma".into()),
                looping: true,
                resting: false,
            },
        });
        // Completing it falls back to the idle posture, not to itself.
        let restored = behavior.finish("ene", 1).expect("leave the gesture");
        assert!(matches!(
            restored.command,
            Command::Motion { motion: None, .. }
        ));
    }

    #[test]
    fn dragging_off_a_perch_resumes_the_idle_posture() {
        let mut behavior = Behaviors::default();
        behavior.record(&Request {
            id: Some(1),
            command: Command::Motion {
                character: "ene".into(),
                motion: Some("perch-idle.vrma".into()),
                looping: true,
                resting: true,
            },
        });
        assert!(behavior.drag("ene", true).is_some());
        assert!(behavior.perch_lost("ene").is_none());
        let released = behavior
            .drag("ene", false)
            .expect("restore the idle posture");
        assert!(matches!(
            released.command,
            Command::Motion {
                motion: None,
                looping: true,
                ..
            }
        ));
    }
}
