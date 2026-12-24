//! Device capabilities derived from the installed motions and loaded avatars.

use crate::{
    motions::Catalog,
    overlay::{Cue, Shown},
};
use anyhow::{Context as _, Result, bail, ensure};
use ene_rpc as w;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The heading the body's capabilities are listed under.
const SOURCE: &str = "本体";

/// Builds one capability from the JSON schema object it advertises.
fn capability(name: &str, title: &str, description: &str, schema: &Value) -> w::Capability {
    w::Capability {
        name: name.into(),
        title: title.into(),
        source: SOURCE.into(),
        description: description.into(),
        schema_json: schema.to_string(),
        read_only: true,
        dialogue: true,
        immediate: true,
        // The companion's own avatar is the person's to grant, and nothing on
        // it acts outside this desktop.
        default_granted: true,
        ..Default::default()
    }
}

fn look_at_capability() -> w::Capability {
    capability(
        "body.look_at",
        "アバターの視線を動かす",
        "Direct the avatar's eye gaze: pass both yaw_deg and pitch_deg, or reset: true \
         to return to neutral.",
        // Providers reject combinators at the top of a tool schema, so the
        // "both angles or a reset" rule is checked when the command is built.
        &json!({
            "type": "object",
            "properties": {
                "yaw_deg": {
                    "type": "number", "minimum": Cue::YAW.start(), "maximum": Cue::YAW.end(),
                    "description": "Horizontal gaze angle in degrees (+left, -right).",
                },
                "pitch_deg": {
                    "type": "number", "minimum": Cue::PITCH.start(), "maximum": Cue::PITCH.end(),
                    "description": "Vertical gaze angle in degrees (+up, -down).",
                },
                "reset": {
                    "type": "boolean",
                    "description": "When true, clears any gaze override back to animation/neutral.",
                },
            },
            "additionalProperties": false,
        }),
    )
}

/// The perch capability: a logical screen position with an optional posture.
fn perch_capability(catalog: &Catalog) -> w::Capability {
    let postures: Vec<_> = catalog.postures().map(Some).chain([None]).collect();
    capability(
        "body.perch",
        "アバターの位置と姿勢を変える",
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

/// What the avatar does for one of these capabilities, in order. Nothing is
/// done unless all of it can be.
pub(crate) fn cues(capability: &str, args: &Value, motions: &Catalog) -> Result<Vec<Cue>> {
    let name = || args["name"].as_str().context("name missing");
    let number = |key: &str| {
        let number = args[key].as_f64().map(|number| number as f32);
        number
            .filter(|number| number.is_finite())
            .with_context(|| format!("{key} must be a finite number"))
    };
    let motion = |name| {
        let motion = motions.motion(name).context("there is no such motion")?;
        Ok::<_, anyhow::Error>(Cue::Motion(motion.clone()))
    };
    Ok(match capability {
        "body.motion" => vec![motion(name()?)?],
        "body.expression" => vec![Cue::Expression(Some(name()?.to_owned()))],
        "body.look_at" if args["reset"].as_bool() == Some(true) => vec![Cue::LookAt(None)],
        "body.look_at" => vec![Cue::look_at(number("yaw_deg")?, number("pitch_deg")?)?],
        "body.perch" => {
            let mut cues = vec![Cue::Place {
                output: args["monitor"].as_str().map(str::to_owned),
                position: [number("x")?, number("y")?],
            }];
            if args["follow_window"].as_bool() == Some(true) {
                cues.push(Cue::Sit);
            }
            if let Some(name) = args["posture"].as_str() {
                let offered = motions.postures().any(|posture| posture == name);
                ensure!(offered, "unsupported perch posture");
                cues.push(motion(name)?);
            }
            cues
        }
        _ => bail!("capability unsupported"),
    })
}

/// What the avatars that are `shown` can do.
pub(crate) fn capabilities(motions: &Catalog, shown: &Shown) -> Vec<w::Capability> {
    let names: Vec<_> = motions.names().map(str::to_owned).collect();
    let mut values = vec![
        preset(
            "body.expression",
            "アバターの表情を変える",
            "Set the facial expression preset on the companion avatar.",
            expressions(shown),
        ),
        look_at_capability(),
        perch_capability(motions),
    ];
    if !names.is_empty() {
        values.push(preset(
            "body.motion",
            "アバターのモーションを再生する",
            "Play a full-body VRM animation preset on the companion avatar.",
            names,
        ));
    }
    values
}

/// Every expression one of the loaded avatars has, the standard ones first. The
/// host's schema is one for the whole device.
fn expressions(shown: &Shown) -> Vec<String> {
    const STANDARD: [&str; 6] = ["neutral", "happy", "angry", "sad", "relaxed", "surprised"];
    let available: BTreeSet<_> = shown
        .values()
        .flatten()
        .map(String::as_str)
        .filter(|name| !name.trim().is_empty())
        .collect();
    let standard = STANDARD
        .into_iter()
        .filter(|name| *name == "neutral" || available.contains(name));
    let own = available
        .iter()
        .copied()
        .filter(|name| !STANDARD.contains(name));
    standard.chain(own).map(str::to_owned).collect()
}

/// The names one capability has room for. The first ones given are kept, so a
/// long list loses its tail instead of the whole capability.
fn fitting(names: Vec<String>) -> Vec<String> {
    let mut room = w::Capability::MAX_SCHEMA - preset_schema(&[]).to_string().len();
    names
        .into_iter()
        .filter(|name| {
            // The name as JSON, and the comma after it.
            let size = json!(name).to_string().len() + 1;
            let fits = name.len() <= w::Capability::MAX_PRESET && size <= room;
            room -= if fits { size } else { 0 };
            fits
        })
        .take(w::Capability::MAX_PRESETS)
        .collect()
}

/// The schema of a capability that takes one named preset.
fn preset_schema(presets: &[String]) -> Value {
    json!({
        "type":"object",
        "properties":{"name":{"type":"string","enum":presets}},
        "required":["name"],
        "additionalProperties":false
    })
}

/// Builds a capability that takes one of `names`, the most important first.
fn preset(name: &str, title: &str, description: &str, names: Vec<String>) -> w::Capability {
    let presets = fitting(names);
    let mut capability = capability(name, title, description, &preset_schema(&presets));
    capability.presets = presets;
    capability
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motions::testing::installed;

    fn shown<const N: usize>(faces: [(&str, &[&str]); N]) -> Shown {
        let faces = faces.into_iter();
        faces
            .map(|(id, names)| (id.into(), names.iter().map(|name| (*name).into()).collect()))
            .collect()
    }

    #[test]
    fn every_advertised_schema_is_a_valid_object_schema() -> Result<()> {
        let root = installed(&["idle-breath.vrma", "perch-idle.vrma"])?;
        let motions = Catalog::load(root.path());
        let capabilities = capabilities(&motions, &shown([("ene", &["happy"])]));
        let offers = |name: &str| capabilities.iter().any(|offered| offered.name == name);
        assert!(offers("body.motion"));
        for capability in capabilities {
            let schema: Value =
                serde_json::from_str(&capability.schema_json).context("schema JSON")?;
            assert_eq!(schema["type"], "object", "{}", capability.name);
            assert_eq!(schema["additionalProperties"], false, "{}", capability.name);
            // Not every provider takes one of these around an object.
            for combinator in ["anyOf", "oneOf", "allOf", "enum", "const", "not"] {
                assert!(schema.get(combinator).is_none(), "{}", capability.name);
            }
            jsonschema::validator_for(&schema).expect("valid schema");
        }
        Ok(())
    }

    #[test]
    fn gaze_requires_both_angles_or_a_reset() -> Result<()> {
        let look = |args: Value| cues("body.look_at", &args, &Catalog::default());
        assert!(look(json!({"yaw_deg": 30})).is_err());
        assert!(look(json!({"yaw_deg": 91, "pitch_deg": 0})).is_err());
        assert!(look(json!({"yaw_deg": 0, "pitch_deg": -61})).is_err());
        let there = Cue::LookAt(Some([90., -60.]));
        assert_eq!(look(json!({"yaw_deg": 90, "pitch_deg": -60}))?, [there]);
        assert_eq!(look(json!({"reset": true}))?, [Cue::LookAt(None)]);
        Ok(())
    }

    #[test]
    fn a_perch_offers_the_installed_postures_and_sits_after_it_stands_there() -> Result<()> {
        let root = installed(&["perch-idle.vrma", "welcome-back.vrma"])?;
        let motions = Catalog::load(root.path());
        let schema: Value = serde_json::from_str(&perch_capability(&motions).schema_json)?;
        let offered = &schema["properties"]["posture"]["enum"];
        assert_eq!(*offered, json!(["sit_idle", null]));
        let perch = |posture| {
            let args = json!({"x": 10, "y": 20, "follow_window": true, "posture": posture});
            cues("body.perch", &args, &motions)
        };
        assert!(perch("sit_swing_legs").is_err());
        // An installed motion that is not a posture cannot be sat in.
        assert!(perch("wave").is_err());
        let there = Cue::Place {
            output: None,
            position: [10., 20.],
        };
        let sitting = motions.motion("sit_idle").context("sit_idle")?.clone();
        assert_eq!(perch("sit_idle")?, [there, Cue::Sit, Cue::Motion(sitting)]);
        Ok(())
    }

    #[test]
    fn a_motion_is_played_as_the_catalog_says() -> Result<()> {
        let root = installed(&["welcome-back.vrma"])?;
        let motions = Catalog::load(root.path());
        let play = |name| cues("body.motion", &json!({"name": name}), &motions);
        let wave = motions.motion("wave").context("wave")?.clone();
        assert!(wave.path.ends_with("welcome-back.vrma"));
        assert_eq!(play("wave")?, [Cue::Motion(wave)]);
        assert!(play("clap").is_err());
        Ok(())
    }

    #[test]
    fn a_long_catalog_keeps_its_leading_motions_within_the_schema_limit() {
        let names: Vec<_> = (0..300)
            .map(|n| format!("motion_{n:03}_{}", "x".repeat(40)))
            .collect();
        let motion = preset("body.motion", "", "", names.clone());
        assert!(motion.is_valid() && !motion.presets.is_empty());
        assert_eq!(motion.presets[..], names[..motion.presets.len()]);
    }

    #[test]
    fn different_models_keep_their_individual_facial_presets() {
        let shown = shown([("a", &["happy", "angry"]), ("b", &["happy", "relaxed"])]);
        assert_eq!(
            expressions(&shown),
            ["neutral", "happy", "angry", "relaxed"]
        );
    }

    #[test]
    fn custom_presets_cannot_crowd_out_the_standard_presets_or_overflow_the_schema() {
        let mut names: Vec<_> = (0..150)
            .map(|n| format!("{n:03}{}", "\"".repeat(60)))
            .collect();
        names.extend(["angry".into(), "surprised".into()]);
        let shown = Shown::from([("companion".into(), names)]);
        let capability = preset("body.expression", "", "", expressions(&shown));
        assert!(capability.is_valid());
        for name in ["angry", "neutral", "surprised"] {
            assert!(capability.presets.iter().any(|preset| preset == name));
        }
    }
}
