//! What a device and the host keep to beside the messages of their connection:
//! how long silence may last, and what one message may carry.
//!
//! The host refuses what breaks these rules, and a message on a stream gets no
//! answer that says so. A device therefore holds its messages to the same rules
//! before it sends them.

use crate::{
    Capability, DeviceHello, OperationResult, Outcome, Perception, ScreenFrame, SubjectKind,
};
use serde_json::{Map, Value, json};
use std::time::Duration;

/// How often each end says that it is there.
pub const PING: Duration = Duration::from_secs(10);
/// How long an end hears nothing before it takes the connection for lost, which is
/// the only thing that notices a machine that went to sleep.
pub const SILENCE: Duration = Duration::from_secs(25);
/// How long a device that lost its connection may come back to what it was doing.
pub const GRACE: Duration = Duration::from_secs(30);

impl DeviceHello {
    /// The most capabilities one device may declare.
    pub const MAX_CAPABILITIES: usize = 128;
}

impl Capability {
    /// The most bytes of a name, a group, a title or a source.
    pub const MAX_LABEL: usize = 100;
    /// The most bytes of a schema, which is what a model is sent.
    pub const MAX_SCHEMA: usize = 8_000;
    /// The most presets one capability may offer.
    pub const MAX_PRESETS: usize = 128;
    /// The most bytes of one preset.
    pub const MAX_PRESET: usize = 128;
    /// The most subjects one capability may declare.
    const MAX_SUBJECTS: usize = 8;

    /// Whether the host takes this in a declaration. One it does not take costs the
    /// device the whole declaration.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let labels = [&self.name, &self.group, &self.title, &self.source];
        let schema = serde_json::from_str::<Map<String, Value>>(&self.schema_json);
        !self.name.is_empty()
            && labels.iter().all(|label| label.len() <= Self::MAX_LABEL)
            && self.schema_json.len() <= Self::MAX_SCHEMA
            && self.presets.len() <= Self::MAX_PRESETS
            && self
                .presets
                .iter()
                .all(|preset| preset.len() <= Self::MAX_PRESET)
            && self.is_named_in_its_group()
            && schema.is_ok_and(|schema| {
                describes_arguments(&schema) && self.declares_known_subjects(&schema)
            })
    }

    /// Whether the name starts with the group it is granted with, so no switch
    /// grants something it does not read as covering.
    fn is_named_in_its_group(&self) -> bool {
        self.group.is_empty() || self.name.starts_with(&format!("{}.", self.group))
    }

    /// Whether every subject names an argument of the schema and a kind the host
    /// knows: a rule sees nothing else of the call.
    fn declares_known_subjects(&self, schema: &Map<String, Value>) -> bool {
        let arguments = schema.get("properties").and_then(Value::as_object);
        self.subjects.len() <= Self::MAX_SUBJECTS
            && self.subjects.iter().all(|subject| {
                matches!(
                    subject.kind.as_known(),
                    Some(SubjectKind::Path | SubjectKind::Command | SubjectKind::Url)
                ) && arguments.is_some_and(|arguments| arguments.contains_key(&subject.argument))
            })
    }
}

/// Whether `schema` can be the arguments of a model's tool as it is. Providers
/// such as `OpenAI` reject a whole request whose tool schema is not a plain object
/// at the top, so a capability that breaks this would silence every reply.
fn describes_arguments(schema: &Map<String, Value>) -> bool {
    schema
        .get("type")
        .is_none_or(|kind| kind.as_str() == Some("object"))
        && ["anyOf", "oneOf", "allOf", "enum", "const", "not"]
            .iter()
            .all(|key| !schema.contains_key(*key))
}

impl OperationResult {
    /// The most bytes of `result_json`.
    pub const MAX_JSON: usize = 64 * 1024;

    /// The result of an operation that was not completed, and why. One that had
    /// started may have changed something, so its outcome is uncertain.
    pub fn incomplete(id: String, uncertain: bool, reason: &str) -> Self {
        let (outcome, status) = if uncertain {
            (Outcome::Unknown, "OUTCOME_UNCERTAIN")
        } else {
            (Outcome::Failed, "FAILED")
        };
        Self {
            id,
            outcome: outcome.into(),
            result_json: json!({ "status": status, "reason": reason }).to_string(),
            ..Self::default()
        }
    }
}

impl Perception {
    /// The most bytes of what was seen, and of what a plugin reads into it.
    pub const MAX_TEXT: usize = 4_000;
}

impl ScreenFrame {
    /// The longest edge in pixels: what a tool that acts on the screen sends as it
    /// is, so a place read off the picture is a place on the screen.
    pub const MAX_EDGE: u32 = 1568;
    /// The most bytes of the JPEG.
    pub const MAX_BYTES: usize = 512 * 1024;

    pub fn new(jpeg: Vec<u8>) -> Self {
        Self {
            jpeg,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CapabilitySubject;
    use serde_json::json;

    fn named(name: &str, group: &str) -> Capability {
        Capability {
            name: name.into(),
            group: group.into(),
            schema_json: "{}".into(),
            ..Default::default()
        }
    }

    /// One switch grants a group, so a name outside it is refused.
    #[test]
    fn a_capability_is_named_in_the_group_it_is_granted_with() {
        assert!(named("plugin.party.wave", "plugin.party").is_valid());
        assert!(named("body.motion", "").is_valid());
        assert!(!named("plugin.party.wave", "plugin.other").is_valid());
        assert!(!named("plugin.party", "plugin.party").is_valid());
        assert!(!named("", "").is_valid());
    }

    #[test]
    fn a_schema_is_a_plain_object_no_provider_refuses() {
        let with = |schema: Value| Capability {
            schema_json: schema.to_string(),
            ..named("body.look_at", "")
        };
        assert!(with(json!({"type": "object"})).is_valid());
        for schema in [
            json!({"type": "object", "anyOf": [{"required": ["reset"]}]}),
            json!({"type": "object", "oneOf": []}),
            json!({"type": "string"}),
            json!([]),
            json!({"$comment": "x".repeat(Capability::MAX_SCHEMA)}),
        ] {
            assert!(!with(schema).is_valid());
        }
    }

    #[test]
    fn a_subject_is_an_argument_the_host_can_match_a_rule_with() {
        let about = |argument: &str, kind: SubjectKind| Capability {
            schema_json: json!({"properties": {"path": {"type": "string"}}}).to_string(),
            subjects: vec![CapabilitySubject {
                argument: argument.into(),
                kind: kind.into(),
                ..Default::default()
            }],
            ..named("work.read", "")
        };
        assert!(about("path", SubjectKind::Path).is_valid());
        assert!(!about("file", SubjectKind::Path).is_valid());
        assert!(!about("path", SubjectKind::Unspecified).is_valid());
    }
}
