//! Device capabilities derived from the installed motions and loaded avatars.

use crate::overlay::{
    core::{avatar::Command, behavior::preset_loops},
    renderer::{Status, motion_path},
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use serde_json::{Value, json};
use std::{collections::BTreeSet, ops::RangeInclusive, path::Path};

const YAW: RangeInclusive<f64> = -90.0..=90.0;
const PITCH: RangeInclusive<f64> = -60.0..=60.0;
const PERCH_POSTURES: &[&str] = &["sit_idle", "sit_swing_legs", "idle"];
/// The host advertises a capability only while its schema stays under this size.
const SCHEMA_LIMIT: usize = 8_000;
/// The most presets one capability may name.
const PRESET_LIMIT: usize = 128;

/// Builds one capability from the JSON schema object it advertises.
fn capability(name: &str, description: &str, schema: &Value) -> w::Capability {
    w::Capability {
        name: name.into(),
        description: description.into(),
        schema_json: schema.to_string(),
        ..Default::default()
    }
}

/// The gaze capability, declared only when a renderer can honour it.
fn look_at_capability() -> w::Capability {
    capability(
        "body.look_at",
        "Direct the avatar's eye gaze using yaw/pitch degrees, or reset to neutral.",
        &json!({
            "type": "object",
            "properties": {
                "yaw_deg": {
                    "type": "number", "minimum": YAW.start(), "maximum": YAW.end(),
                    "description": "Horizontal gaze angle in degrees (+left, -right).",
                },
                "pitch_deg": {
                    "type": "number", "minimum": PITCH.start(), "maximum": PITCH.end(),
                    "description": "Vertical gaze angle in degrees (+up, -down).",
                },
                "reset": {
                    "type": "boolean",
                    "description": "When true, clears any gaze override back to animation/neutral.",
                },
            },
            "anyOf": [
                {"required": ["yaw_deg", "pitch_deg"]},
                {"required": ["reset"], "properties": {"reset": {"const": true}}},
            ],
            "additionalProperties": false,
        }),
    )
}

/// The perch capability: a logical screen position with an optional posture.
fn perch_capability(assets: &Path) -> w::Capability {
    let postures: Vec<_> = PERCH_POSTURES
        .iter()
        .copied()
        .filter(|name| motion_asset(assets, name).is_ok())
        .map(Some)
        .chain([None])
        .collect();
    capability(
        "body.perch",
        "Move the avatar to logical screen coordinates (e.g. a window edge) and \
         optionally sit.",
        &json!({
            "type": "object",
            "properties": {
                "x": {"type": "number", "description": "Logical X coordinate on the monitor."},
                "y": {"type": "number", "description": "Logical Y coordinate on the monitor."},
                "monitor": {"type": ["string", "null"], "description": "Optional target monitor name."},
                "follow_window": {"type": "boolean", "description": "Follow the foreground window's top edge on Windows."},
                "posture": {
                    "type": ["string", "null"],
                    "enum": postures,
                    "description": "Optional resting posture to pair with the perch position.",
                },
            },
            "required": ["x", "y"],
            "additionalProperties": false,
        }),
    )
}

/// Resolves a preset to its asset and default loop setting.
fn motion_asset(assets: &Path, name: &str) -> Result<(String, bool)> {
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
    let path = motion_path(assets, &format!("{file}.vrma")).context("motion asset not found")?;
    Ok((path, preset_loops(file)))
}

/// Resolves built-in operations completely before the renderer receives a command.
pub(crate) fn commands(
    capability: &str,
    character: &str,
    args: &Value,
    assets: &Path,
) -> Result<Option<Vec<Command>>> {
    let name = || args["name"].as_str().context("gesture name missing");
    let number = |key: &str| {
        args[key]
            .as_f64()
            .filter(|value| (*value as f32).is_finite())
            .with_context(|| format!("{key} must be a finite number"))
    };
    let motion = |name| {
        let (path, looping) = motion_asset(assets, name)?;
        Ok::<_, anyhow::Error>(Command::Motion {
            character: character.into(),
            motion: Some(path),
            looping,
        })
    };
    let command = match capability {
        "body.motion" => motion(name()?)?,
        "body.expression" => {
            let name = name()?;
            Command::Expression {
                character: character.into(),
                name: (name != "neutral").then(|| name.to_owned()),
            }
        }
        "body.look_at" => {
            let (yaw_deg, pitch_deg) = if args["reset"].as_bool() == Some(true) {
                (None, None)
            } else {
                // The host validates the declared schema, which bounds both angles.
                let (yaw, pitch) = (number("yaw_deg")?, number("pitch_deg")?);
                (Some(yaw as f32), Some(pitch as f32))
            };
            Command::LookAt {
                character: character.into(),
                yaw_deg,
                pitch_deg,
            }
        }
        "body.perch" => {
            let place = Command::Place {
                character: character.into(),
                monitor: args["monitor"].as_str().map(str::to_owned),
                position: [number("x")? as f32, number("y")? as f32],
                follow_foreground: args["follow_window"].as_bool().unwrap_or_default(),
            };
            let posture = args["posture"]
                .as_str()
                .map(|name| {
                    ensure!(PERCH_POSTURES.contains(&name), "unsupported perch posture");
                    motion(name)
                })
                .transpose()?;
            return Ok(Some(std::iter::once(place).chain(posture).collect()));
        }
        _ => return Ok(None),
    };
    Ok(Some(vec![command]))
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
        perch_capability(assets),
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
        if supported.len() == PRESET_LIMIT {
            break;
        }
        // One separator follows the existing entries, including `neutral`.
        let size = json!(name).to_string().len() + 1;
        if schema_size + size <= SCHEMA_LIMIT {
            schema_size += size;
            supported.push(name.to_owned());
        }
    }
    supported.sort_unstable();
    supported
}

/// Builds a capability that takes one named preset.
fn preset(name: &str, description: &str, presets: Vec<String>) -> w::Capability {
    let schema = json!({
        "type":"object",
        "properties":{"name":{"type":"string","enum":presets.clone()}},
        "required":["name"],
        "additionalProperties":false
    });
    let mut capability = capability(name, description, &schema);
    capability.presets = presets;
    capability
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_schema_is_a_valid_object_schema() -> Result<()> {
        let root = tempfile::tempdir()?;
        let motions = root.path().join("vrma");
        std::fs::create_dir(&motions)?;
        std::fs::write(motions.join("idle-breath.vrma"), [])?;
        std::fs::write(motions.join("perch-idle.vrma"), [])?;
        let mut status = Status::default();
        status
            .expressions
            .insert("ene".into(), vec!["happy".into()]);
        let capabilities = capabilities(root.path(), &status);
        assert!(
            capabilities
                .iter()
                .any(|capability| capability.name == "body.motion")
        );
        for capability in capabilities {
            let schema: Value =
                serde_json::from_str(&capability.schema_json).context("schema JSON")?;
            assert_eq!(schema["type"], "object", "{}", capability.name);
            assert_eq!(schema["additionalProperties"], false, "{}", capability.name);
            jsonschema::validator_for(&schema).expect("valid schema");
        }
        Ok(())
    }

    #[test]
    fn gaze_requires_both_angles_or_a_reset() -> Result<()> {
        let assets = Path::new("");
        let name = "body.look_at";
        assert!(commands(name, "ene", &json!({"yaw_deg": 30}), assets).is_err());
        let schema: Value = serde_json::from_str(&look_at_capability().schema_json)?;
        let schema = jsonschema::validator_for(&schema).expect("valid schema");
        assert!(!schema.is_valid(&json!({"yaw_deg": 91, "pitch_deg": 0})));
        assert!(!schema.is_valid(&json!({"yaw_deg": 0, "pitch_deg": -61})));
        assert!(schema.is_valid(&json!({"yaw_deg": 90, "pitch_deg": -60})));
        for (input, yaw, pitch) in [
            (
                json!({"yaw_deg": 90, "pitch_deg": -60}),
                Some(90.0),
                Some(-60.0),
            ),
            (json!({"reset": true}), None, None),
        ] {
            let plan = commands(name, "ene", &input, assets)?.expect("built-in command");
            assert!(
                matches!(plan.as_slice(), [Command::LookAt { yaw_deg, pitch_deg, .. }] if *yaw_deg == yaw && *pitch_deg == pitch)
            );
        }
        Ok(())
    }

    #[test]
    fn perch_advertises_available_postures_and_plans_them_before_placement() -> Result<()> {
        let root = tempfile::tempdir()?;
        let motions = root.path().join("vrma");
        std::fs::create_dir(&motions)?;
        std::fs::write(motions.join("perch-idle.vrma"), [])?;
        let capability = perch_capability(root.path());
        let schema: Value = serde_json::from_str(&capability.schema_json)?;
        assert_eq!(
            schema["properties"]["posture"]["enum"],
            json!(["sit_idle", null])
        );
        let perch = |posture| {
            commands(
                &capability.name,
                "ene",
                &json!({"x": 10, "y": 20, "posture": posture}),
                root.path(),
            )
        };
        assert!(perch("sit_swing_legs").is_err());
        let plan = perch("sit_idle")?.expect("built-in command");
        assert!(matches!(
            plan.as_slice(),
            [Command::Place { .. }, Command::Motion { looping: true, .. }]
        ));
        Ok(())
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
