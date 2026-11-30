//! Applies local and host motion priorities to the overlay command stream.

use crate::renderer::normalize_path;
use ene_client_core::{
    avatar::{Command, Request},
    behavior::{Activity, BehaviorArbiter, Motion, Selection, is_resting_motion},
};
use std::{collections::HashMap, path::Path};

#[derive(Default)]
pub(crate) struct Behaviors {
    companions: HashMap<String, BehaviorArbiter>,
    selected: String,
    activity: Activity,
    assets: Assets,
}

#[derive(Default)]
struct Assets {
    idle: Option<String>,
    drag: Option<String>,
    listening: Option<String>,
    thinking: Option<String>,
    offline: Option<String>,
    head_pat: Option<String>,
    tap: Option<String>,
}

impl Behaviors {
    pub(crate) fn new(root: &Path) -> Self {
        let motion = |file| normalize_path(&root.join("vrma").join(file));
        Self {
            assets: Assets {
                idle: motion("idle-breath.vrma"),
                drag: motion("drag-held.vrma"),
                listening: motion("listen-active.vrma"),
                thinking: motion("task-think.vrma"),
                offline: motion("sleepy-nod.vrma"),
                head_pat: motion("head-pat.vrma"),
                tap: motion("tap-surprise.vrma"),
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
            | Command::Set { character, config }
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
            } => {
                let behavior = self.companions.entry(character.clone()).or_default();
                if *looping
                    && let Some(path) = motion
                    && is_resting_motion(path)
                {
                    behavior.set_base(Some(path.clone()));
                    behavior.clear_host();
                } else {
                    behavior.apply_host(
                        id,
                        Motion {
                            path: motion.clone(),
                            looping: *looping,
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
        let motion = if head {
            &self.assets.head_pat
        } else {
            &self.assets.tap
        };
        behavior.apply_host(
            id,
            Motion {
                path: Some(motion.as_ref()?.clone()),
                looping: false,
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
    let (id, motion, looping) = match selected {
        Selection::Dragging => (None, assets.drag.clone(), true),
        Selection::Host { id, motion } => (Some(id), motion.path.clone(), motion.looping),
        Selection::Activity(activity) => {
            let motion = match activity {
                Activity::Idle => &assets.idle,
                Activity::Listening => &assets.listening,
                Activity::Thinking | Activity::Approval => &assets.thinking,
                Activity::Offline => &assets.offline,
            };
            (None, motion.clone().or_else(|| assets.idle.clone()), true)
        }
        Selection::Base(base) => (
            None,
            base.map(str::to_owned).or_else(|| assets.idle.clone()),
            true,
        ),
    };
    Request {
        id,
        command: Command::Motion {
            character: character.into(),
            motion,
            looping,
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
    fn dragging_off_a_perch_resumes_the_idle_posture() {
        let mut behavior = Behaviors::default();
        behavior.record(&Request {
            id: Some(1),
            command: Command::Motion {
                character: "ene".into(),
                motion: Some("perch-idle.vrma".into()),
                looping: true,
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
