//! Scene-level tests for the bundled avatar and the outline fixture.
//!
//! The shading itself is covered by the renderer crate's own tests; these drive
//! the real command channel and character state machine through [`Control`].

use crate::overlay::{
    control::Control,
    core::{
        avatar::{AvatarEvent, AvatarStatus, CharacterConfig, Command, Event, Request},
        frame::AvatarFrameState,
    },
    desktop::Output,
};
use anyhow::{Context, Result};
use ene_vrm_wgpu::character::AvatarState;
use glam::Vec2;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn draws_the_bundled_avatar_with_motion_expression_lipsync_and_transparency() -> Result<()> {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
    let mut scene = Scene::load(CharacterConfig {
        motion: Some(
            assets
                .join("motions/idle-breath.vrma")
                .display()
                .to_string(),
        ),
        size_percent: 75.,
        position: Some([256., 480.]),
        ..CharacterConfig::for_model(assets.join("characters/ene/ENE.vrm").display().to_string())
    })?;
    let character = "test".to_owned();
    assert!(
        scene
            .events
            .try_iter()
            .any(|event| matches!(event, Event::Avatar(
        AvatarEvent::State { status: AvatarStatus::Ready, expressions, .. }
    ) if expressions.iter().any(|name| name == "happy")))
    );

    scene.commands.send(Request {
        id: None,
        command: Command::Expression {
            character: character.clone(),
            name: Some("happy".into()),
        },
    })?;
    scene.commands.send(Request {
        id: None,
        command: Command::LookAt {
            character: character.clone(),
            yaw_deg: Some(40.),
            pitch_deg: Some(10.),
        },
    })?;
    scene.audio.set_speaker(&character);
    scene.audio.set_playing(true);
    scene.audio.set_amplitude(0.8);
    scene
        .control
        .tick(Instant::now() + Duration::from_millis(320), None)?;
    let actor = &scene.control.characters[0];
    assert!(actor.lip_level > 0.5 && actor.expression_weight > 0.5);
    assert_eq!(actor.gaze, Some((40., 10.)));
    assert!(actor.head().is_some());
    let posed = (actor.lip_level, actor.expression_weight, actor.head());

    scene.audio.set_locked(true);
    assert_eq!(
        scene
            .control
            .tick(Instant::now() + Duration::from_millis(500), None)?,
        Some(false)
    );
    let lived = &scene.control.characters[0];
    assert_eq!(
        (lived.lip_level, lived.expression_weight, lived.head()),
        posed
    );
    assert_eq!(scene.control.regions[&0].0, []);
    Ok(())
}

#[test]
fn outline_width_samples_the_animated_uv() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // A back-facing triangle with normals pointing right, drawn with an outlined
    // material whose outline width is multiplied by an animated UV texture.
    let vertices: [[f32; 3]; 6] = [
        [0., 0., 0.],
        [0., 0.25, 0.],
        [0.25, 0., 0.],
        [1., 0., 0.],
        [1., 0., 0.],
        [1., 0., 0.],
    ];
    let vertex_bytes = vertices
        .iter()
        .flatten()
        .flat_map(|value| value.to_le_bytes())
        .collect::<Vec<u8>>();
    std::fs::write(dir.path().join("triangle.bin"), vertex_bytes)?;
    let mut width = image::RgbaImage::new(2, 1);
    width.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
    width.save(dir.path().join("width.png"))?;
    let model = dir.path().join("outline.vrm");
    std::fs::write(
        &model,
        serde_json::to_vec(&serde_json::json!({
            "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}],
            "extensions":{"VRMC_vrm":{"specVersion":"1.0","humanoid":{"humanBones":{}}}},
            "nodes":[{"mesh":0}], "meshes":[{"primitives":[{"attributes":{"POSITION":0,"NORMAL":1},"material":0}]}],
            "buffers":[{"byteLength":72,"uri":"triangle.bin"}],
            "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":36}],
            "accessors":[
                {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[0.25,0.25,0]},
                {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}
            ],
            "images":[{"uri":"width.png"}], "samplers":[{"magFilter":9728,"minFilter":9728}],
            "textures":[{"source":0,"sampler":0}],
            "materials":[{"extensions":{"VRMC_materials_mtoon":{
                "specVersion":"1.0","outlineWidthMode":"worldCoordinates","outlineWidthFactor":0.1,
                "uvAnimationScrollXSpeedFactor":0.5,"outlineWidthMultiplyTexture":{"index":0}
            }}}]
        }))?,
    )?;
    let scene = Scene::load(CharacterConfig::for_model(model.display().to_string()))?;
    let actor = &scene.control.characters[0];
    assert_eq!(actor.state, AvatarState::Ready);
    let placement = actor
        .placement
        .context("the outlined avatar has no placement")?;
    // The material asks for a 0.1 m outline and the default scale draws 1 m as
    // 320 logical pixels, so the expanded outline reaches 32 pixels outwards.
    assert!((placement.scale * 0.1 - 32.).abs() < 0.001);
    Ok(())
}

struct Scene {
    commands: flume::Sender<Request>,
    events: flume::Receiver<Event>,
    audio: Arc<AvatarFrameState>,
    control: Control,
}

impl Scene {
    fn load(config: CharacterConfig) -> Result<Self> {
        let (commands, inbox) = flume::unbounded();
        let (outbox, events) = flume::unbounded();
        let audio = Arc::new(AvatarFrameState::default());
        let mut control = Control::new(inbox, outbox, audio.clone(), None)?;
        control.set_output(Output {
            key: 0,
            name: "test".into(),
            origin: Vec2::ZERO,
            size: Vec2::splat(512.),
            avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
            units_per_logical_pixel: 1.,
            buffer_scale: 1.,
        });
        commands.send(Request {
            id: Some(1),
            command: Command::Add {
                character: "test".into(),
                config,
            },
        })?;
        let start = Instant::now();
        loop {
            control.tick(Instant::now(), None)?;
            match control.characters.first().map(|actor| &actor.state) {
                Some(AvatarState::Error(error)) => anyhow::bail!("{error}"),
                Some(AvatarState::Ready) => break,
                _ => {}
            }
            anyhow::ensure!(
                start.elapsed() < Duration::from_secs(120),
                "VRM did not load"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Self {
            commands,
            events,
            audio,
            control,
        })
    }
}
