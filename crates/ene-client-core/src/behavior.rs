//! Resolves a companion's motion across user interaction, host and local state.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Idle,
    Listening,
    Thinking,
    Approval,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Motion {
    pub path: Option<String>,
    pub looping: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HostMotion {
    id: u64,
    motion: Motion,
}

#[derive(Debug, Default)]
pub struct BehaviorArbiter {
    base: Option<String>,
    activity: Activity,
    host: Option<HostMotion>,
    dragging: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    Dragging,
    Host { id: u64, motion: &'a Motion },
    Activity(Activity),
    Base(Option<&'a str>),
}

impl BehaviorArbiter {
    pub fn select(&self) -> Selection<'_> {
        if self.dragging {
            Selection::Dragging
        } else if let Some(host) = &self.host {
            Selection::Host {
                id: host.id,
                motion: &host.motion,
            }
        } else if self.activity != Activity::Idle {
            Selection::Activity(self.activity)
        } else {
            Selection::Base(self.base.as_deref())
        }
    }

    pub fn set_base(&mut self, path: Option<String>) {
        self.base = path;
    }

    pub fn apply_host(&mut self, id: u64, motion: Motion) {
        self.host = Some(HostMotion { id, motion });
    }

    pub fn clear_host(&mut self) {
        self.host = None;
    }

    pub fn finish_host(&mut self, id: u64) -> bool {
        if self.host.as_ref().is_some_and(|host| host.id == id) {
            self.host = None;
            return !self.dragging;
        }
        false
    }

    pub fn set_activity(&mut self, activity: Activity) -> bool {
        let changed = self.activity != activity;
        self.activity = activity;
        changed && self.host.is_none() && !self.dragging
    }

    pub fn set_dragging(&mut self, dragging: bool) -> bool {
        let changed = self.dragging != dragging;
        self.dragging = dragging;
        changed
    }
}

const LOOPING_REST_MOTIONS: &[&str] = &[
    "idle-breath",
    "idle-sway",
    "idle-hands-behind",
    "music-groove",
    "perch-idle",
    "perch-kick",
];

/// Whether a preset loops, given its normalized file stem.
pub fn preset_loops(stem: &str) -> bool {
    LOOPING_REST_MOTIONS.contains(&stem) || stem == "drag-held"
}

pub fn is_resting_motion(path: &str) -> bool {
    std::path::Path::new(path).file_stem().is_some_and(|stem| {
        let stem = stem
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace('_', "-");
        LOOPING_REST_MOTIONS.contains(&stem.as_str()) || stem == "sleepy-nod"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragging_loops_at_active_pacing_and_a_sleepy_nod_can_play_once() {
        assert!(preset_loops("perch-idle"));
        assert!(is_resting_motion("vrma/Perch_Idle.vrma"));
        assert!(preset_loops("drag-held"));
        assert!(!is_resting_motion("drag-held.vrma"));
        assert!(!preset_loops("sleepy-nod"));
        assert!(is_resting_motion("sleepy-nod.vrma"));
    }

    #[test]
    fn drag_overrides_a_host_gesture_then_reveals_the_latest_activity() {
        let mut behavior = BehaviorArbiter::default();
        behavior.set_base(Some("seated".into()));
        assert_eq!(behavior.select(), Selection::Base(Some("seated")));
        assert!(behavior.set_activity(Activity::Listening));
        let gesture = Motion {
            path: Some("wave".into()),
            looping: false,
        };
        behavior.apply_host(2, gesture.clone());
        assert_eq!(
            behavior.select(),
            Selection::Host {
                id: 2,
                motion: &gesture
            }
        );
        assert!(behavior.set_dragging(true));
        assert_eq!(behavior.select(), Selection::Dragging);
        assert!(!behavior.set_activity(Activity::Approval));
        assert!(behavior.set_dragging(false));
        assert_eq!(
            behavior.select(),
            Selection::Host {
                id: 2,
                motion: &gesture
            }
        );
        assert!(behavior.finish_host(2));
        assert_eq!(behavior.select(), Selection::Activity(Activity::Approval));
        assert!(behavior.set_activity(Activity::Idle));
        assert_eq!(behavior.select(), Selection::Base(Some("seated")));
    }

    #[test]
    fn completion_of_a_superseded_playback_preserves_the_newer_motion() {
        let mut behavior = BehaviorArbiter::default();
        let motion = Motion {
            path: None,
            looping: true,
        };
        behavior.apply_host(1, motion.clone());
        behavior.apply_host(2, motion.clone());
        assert!(!behavior.finish_host(1));
        assert_eq!(
            behavior.select(),
            Selection::Host {
                id: 2,
                motion: &motion
            }
        );
    }
}
