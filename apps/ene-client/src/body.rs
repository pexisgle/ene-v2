//! Device capabilities derived from the installed motions and loaded avatars.

use crate::renderer::{Status, normalize_path};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use serde_json::json;
use std::{collections::BTreeSet, path::Path};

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

/// Resolves a preset to its asset and default loop setting.
pub(crate) fn motion_asset(assets: &Path, name: &str) -> Result<(String, bool)> {
    let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
    let file = match normalized.as_str() {
        "idle" => "idle-breath",
        "look-around" => "idle-look-around",
        "adjust-posture" => "guarded-idle",
        "nod" => "acknowledge",
        "tilt-head" => "task-think",
        "stretch" => "break-stretch",
        "wave" => "welcome-back",
        "bow" => "polite-bow",
        "goodbye" => "goodbye-wave",
        "peek" => "peek-curious",
        "surprised" => "tap-surprise",
        "shy" => "shy-fidget",
        "cheer" => "cheer-encourage",
        "sit" | "sit-idle" => "perch-idle",
        "sit-swing-legs" => "perch-kick",
        "sit-wave" => "perch-greet",
        "listen" => "listen-active",
        "explain" => "speak-explain",
        "shake-head" => "disagree",
        other => other,
    };
    ensure!(
        !file.is_empty()
            && file
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "invalid motion name"
    );
    let path = normalize_path(&assets.join("vrma").join(format!("{file}.vrma")))
        .context("motion asset not found")?;
    Ok((path, ene_client_core::behavior::preset_loops(file)))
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
    let motions = MOTIONS
        .iter()
        .filter(|name| motion_asset(assets, name).is_ok())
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
    const LEGACY: &[&str] = &["neutral", "happy", "angry", "sad", "relaxed", "surprised"];
    let available: BTreeSet<_> = status
        .expressions
        .values()
        .flatten()
        .map(String::as_str)
        .filter(|name| !name.trim().is_empty() && name.len() <= 64)
        .collect();
    let mut supported: Vec<_> = LEGACY
        .iter()
        .copied()
        .filter(|name| *name == "neutral" || available.contains(name))
        .map(str::to_owned)
        .collect();
    // The host's schema is device-wide, so advertise presets used by any avatar.
    // Keep every available legacy preset ahead of custom names within the RPC size limits.
    let mut schema_size = preset("body.expression", "", supported.clone())
        .schema_json
        .len();
    for name in available.into_iter().filter(|name| !LEGACY.contains(name)) {
        if supported.len() == 128 {
            break;
        }
        // One separator follows the existing entries, including `neutral`.
        let size = json!(name).to_string().len() + 1;
        if schema_size + size <= 8_000 {
            schema_size += size;
            supported.push(name.to_owned());
        }
    }
    supported.sort_unstable();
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
    fn different_models_keep_their_individual_facial_presets() {
        let mut status = Status::default();
        status.expressions.extend([
            ("a".into(), vec!["happy".into(), "angry".into()]),
            ("b".into(), vec!["happy".into(), "relaxed".into()]),
        ]);
        assert_eq!(
            expressions(&status),
            ["angry", "happy", "neutral", "relaxed"]
        );
    }

    #[test]
    fn custom_presets_cannot_crowd_out_the_standard_presets_or_overflow_the_schema() {
        let mut names: Vec<_> = (0..150)
            .map(|n| format!("{n:03}{}", "\"".repeat(60)))
            .collect();
        names.extend(["angry".into(), "surprised".into()]);
        let mut status = Status::default();
        status.expressions.insert("companion".into(), names);
        let capability = preset("body.expression", "", expressions(&status));
        assert!(capability.presets.len() <= 128);
        assert!(capability.schema_json.len() <= 8_000);
        for name in ["angry", "neutral", "surprised"] {
            assert!(capability.presets.iter().any(|preset| preset == name));
        }
    }
}
