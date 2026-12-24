//! The state of mind a companion carries between conversations.

use serde::{Deserialize, Serialize};

const EMOTION_TTL: i64 = 6 * 3600;

/// Clears an emotion that was last observed at least [`EMOTION_TTL`] ago.
pub fn expire_emotion(emotion: &mut String, observed_at: i64, now: i64) {
    if now.saturating_sub(observed_at) >= EMOTION_TTL {
        emotion.clear();
    }
}

/// A partial `心の状態` update from `記憶の整理`. An omitted field stays as the
/// dialogue already left it, so reflection can never erase what it did not see.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MindPatch {
    pub emotion: Option<String>,
    pub relationship: Option<String>,
    pub tendencies: Option<Vec<String>>,
    pub interests: Option<Vec<String>>,
}

impl MindPatch {
    pub fn is_empty(&self) -> bool {
        self.emotion.is_none()
            && self.relationship.is_none()
            && self.tendencies.is_none()
            && self.interests.is_none()
    }

    /// Folds a later patch into this one; the later patch wins per field.
    pub fn merge(&mut self, later: Self) {
        self.emotion = later.emotion.or(self.emotion.take());
        self.relationship = later.relationship.or(self.relationship.take());
        self.tendencies = later.tendencies.or(self.tendencies.take());
        self.interests = later.interests.or(self.interests.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emotion_expires_at_the_ttl_boundary() {
        let mut fresh = "calm".to_owned();
        expire_emotion(&mut fresh, 100, 100 + EMOTION_TTL - 1);
        assert_eq!(fresh, "calm");
        expire_emotion(&mut fresh, 100, 100 + EMOTION_TTL);
        assert_eq!(fresh, "");
    }

    #[test]
    fn a_later_patch_wins_per_field_when_merged() {
        let mut combined = MindPatch {
            emotion: Some("calm".into()),
            interests: Some(vec!["tea".into()]),
            ..Default::default()
        };
        combined.merge(MindPatch {
            emotion: Some("happy".into()),
            relationship: Some("friend".into()),
            ..Default::default()
        });
        assert_eq!(combined.emotion.as_deref(), Some("happy"));
        assert_eq!(combined.relationship.as_deref(), Some("friend"));
        assert_eq!(combined.interests, Some(vec!["tea".to_owned()]));
        assert!(combined.tendencies.is_none());
    }
}
