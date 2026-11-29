//! Device capabilities derived from the installed motions and loaded avatars.

use crate::renderer::Status;
use ene_rpc as w;
use serde_json::json;
use std::path::Path;

/// The gaze capability, declared only when a renderer can honour it.
fn look_at_capability() -> w::Capability {
    w::Capability {
        name: "body.look_at".into(),
        description: "Direct the avatar's eye gaze using yaw/pitch degrees, or reset to neutral."
            .into(),
        schema_json: serde_json::json!({
            "type": "object",
            "properties": {
                "yaw_deg": {
                    "type": "number", "minimum": -90, "maximum": 90,
                    "description": "Horizontal gaze angle in degrees (+left, -right).",
                },
                "pitch_deg": {
                    "type": "number", "minimum": -60, "maximum": 60,
                    "description": "Vertical gaze angle in degrees (+up, -down).",
                },
                "reset": {
                    "type": "boolean",
                    "description": "When true, clears any gaze override back to animation/neutral.",
                },
            },
            "additionalProperties": false,
        })
        .to_string(),
        ..Default::default()
    }
}

/// The perch capability: a logical screen position with an optional posture.
fn perch_capability() -> w::Capability {
    w::Capability {
        name: "body.perch".into(),
        description: "Move the avatar to logical screen coordinates (e.g. a window edge) and \
                      optionally sit."
            .into(),
        schema_json: serde_json::json!({
            "type": "object",
            "properties": {
                "x": {"type": "number", "description": "Logical X coordinate on the monitor."},
                "y": {"type": "number", "description": "Logical Y coordinate on the monitor."},
                "monitor": {"type": ["string", "null"], "description": "Optional target monitor name."},
                "follow_window": {"type": "boolean", "description": "Follow the foreground window's top edge on Windows."},
                "posture": {
                    "type": ["string", "null"],
                    "enum": ["sit_idle", "sit_swing_legs", "idle", null],
                    "description": "Optional resting posture to pair with the perch position.",
                },
            },
            "required": ["x", "y"],
            "additionalProperties": false,
        })
        .to_string(),
        ..Default::default()
    }
}

const MOTIONS: &[&str] = &[
    "idle",
    "idle_sway",
    "idle_hands_behind",
    "look_around",
    "adjust_posture",
    "sleepy_nod",
    "nod",
    "tilt_head",
    "stretch",
    "wave",
    "ask_question",
    "task_complete",
    "apologize",
    "yawn",
    "deep_breath",
    "shrug",
    "bow",
    "goodbye",
    "peek",
    "beckon",
    "head_pat",
    "surprised",
    "shy",
    "happy_bounce",
    "clap",
    "cheer",
    "music_groove",
    "sit_idle",
    "sit_swing_legs",
    "sit_wave",
    "drag_held",
    "listen",
    "explain",
    "shake_head",
    "aha",
];

pub(crate) fn capabilities(assets: &Path, status: &Status) -> Vec<w::Capability> {
    if status.expressions.is_empty() {
        return Vec::new();
    }
    let motions = MOTIONS
        .iter()
        .filter(|name| crate::network::motion_asset(assets, name).is_ok())
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut values = vec![
        preset(
            "body.expression",
            "Set the facial expression preset on the companion avatar.",
            expressions(status),
        ),
        look_at_capability(),
        perch_capability(),
    ];
    if !motions.is_empty() {
        values.push(preset(
            "body.motion",
            "Play a full-body VRM animation preset on the companion avatar.",
            motions,
        ));
    }
    values
}

fn expressions(status: &Status) -> Vec<String> {
    let mut models = status.expressions.values();
    let mut supported = vec!["neutral".to_owned()];
    if let Some(first) = models.next() {
        supported.extend(
            first
                .iter()
                .filter(|name| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "neutral"
                            | "aa"
                            | "ih"
                            | "ou"
                            | "ee"
                            | "oh"
                            | "blink"
                            | "blinkleft"
                            | "blinkright"
                            | "lookup"
                            | "lookdown"
                            | "lookleft"
                            | "lookright"
                    ) && models.clone().all(|model| model.contains(name))
                })
                .cloned(),
        );
    }
    supported.sort_unstable();
    supported.dedup();
    supported
}

fn preset(name: &str, description: &str, presets: Vec<String>) -> w::Capability {
    let schema = json!({
        "type":"object",
        "properties":{"name":{"type":"string","enum":presets}},
        "required":["name"],
        "additionalProperties":false
    });
    w::Capability {
        name: name.into(),
        description: description.into(),
        schema_json: schema.to_string(),
        presets,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_geometry_capabilities_use_object_schemas() {
        for capability in [look_at_capability(), perch_capability()] {
            let schema: serde_json::Value =
                serde_json::from_str(&capability.schema_json).expect("schema JSON");
            assert_eq!(schema["type"], "object", "{}", capability.name);
            assert_eq!(schema["additionalProperties"], false, "{}", capability.name);
        }
    }

    #[test]
    fn different_models_offer_their_shared_facial_presets() {
        let status = Status {
            ready: true,
            expressions: [
                (
                    "a".into(),
                    vec!["happy".into(), "angry".into(), "aa".into()],
                ),
                (
                    "b".into(),
                    vec!["happy".into(), "relaxed".into(), "aa".into()],
                ),
            ]
            .into(),
        };
        assert_eq!(expressions(&status), ["happy", "neutral"]);
    }
}
