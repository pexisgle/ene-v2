use super::*;
use crate::{character::Config, control::Control};
use ene_client_core::{
    avatar::{AvatarEvent, AvatarStatus, Command, FrameOutput, Request},
    frame::AvatarFrameState,
};
use glam::Vec2;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires a native wgpu adapter"]
fn draws_the_bundled_avatar_with_motion_expression_lipsync_and_transparency() -> Result<()> {
    let gpu = Graphics::open(&super::super::instance(), None)?;
    let mut pipelines = Pipelines::new(TextureFormat::Rgba8Unorm);
    let _shader = pipelines.get(&gpu, Key::new(&crate::asset::Material::default(), false));
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
    let Scene {
        commands,
        events,
        audio,
        mut control,
        output,
    } = Scene::load(
        &gpu,
        Config {
            motion: Some(assets.join("vrma/idle-breath.vrma").display().to_string()),
            size_percent: 75.,
            position: Some([256., 480.]),
            ..Config::for_model(assets.join("ENE.vrm").display().to_string())
        },
    )?;
    let character = "test".to_owned();
    let first = capture(&gpu, &output, &control)?;
    assert!(first.as_chunks::<4>().0.iter().any(|pixel| pixel[3] == 0));
    assert!(
        first
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] == 255 && pixel[..3] != [0; 3])
            .count()
            > 2_000
    );
    assert!(
        events
            .try_iter()
            .any(|event| matches!(event, FrameOutput::Event(
        AvatarEvent::State { status: AvatarStatus::Ready, expressions, .. }
    ) if expressions.iter().any(|name| name == "happy")))
    );

    commands.send(Request {
        id: None,
        command: Command::Expression {
            character: character.clone(),
            name: Some("happy".into()),
        },
    })?;
    commands.send(Request {
        id: None,
        command: Command::LookAt {
            character: character.clone(),
            yaw_deg: Some(40.),
            pitch_deg: Some(10.),
        },
    })?;
    audio.set_speaker(&character);
    audio.set_playing(true);
    audio.set_amplitude(0.8);
    control.tick(Instant::now() + Duration::from_millis(320), Some(&gpu))?;
    let actor = &control.characters[0];
    assert!(actor.lip_level > 0.5 && actor.expression_weight > 0.5);
    assert!(actor.times().iter().any(|&time| time > 0.));
    assert!(actor.head().is_some());
    let second = capture(&gpu, &output, &control)?;
    assert_ne!(first, second);

    let seek = actor.times();
    audio.set_locked(true);
    assert_eq!(
        control.tick(Instant::now() + Duration::from_millis(500), Some(&gpu))?,
        Some(false)
    );
    assert_eq!(control.characters[0].times(), seek);
    assert_eq!(control.regions[&0].0, []);
    Ok(())
}

#[test]
#[ignore = "requires a native wgpu adapter"]
fn outline_width_samples_the_animated_uv() -> Result<()> {
    let gpu = Graphics::open(&super::super::instance(), None)?;
    let dir = tempfile::tempdir()?;
    // A back-facing triangle with normals pointing right is visible only in the outline pass.
    let vertices = [
        [0., 0., 0.],
        [0., 0.25, 0.],
        [0.25, 0., 0.],
        [1., 0., 0.],
        [1., 0., 0.],
        [1., 0., 0.],
    ];
    let vertex_bytes: &[u8] = bytemuck::cast_slice::<[f32; 3], _>(&vertices);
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
    let Scene {
        mut control,
        output,
        ..
    } = Scene::load(&gpu, Config::for_model(model.display().to_string()))?;
    let mut left_edge = |time| -> Result<usize> {
        control.time = time;
        capture(&gpu, &output, &control)?
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[3] == 255)
            .map(|(n, _)| n % 512)
            .min()
            .context("outline is missing")
    };
    // 0.1 model metres at the default scale shifts every vertex by 32 pixels.
    assert_eq!(left_edge(1.)?, left_edge(0.)? + 32);
    Ok(())
}

struct Scene {
    commands: flume::Sender<Request>,
    events: flume::Receiver<FrameOutput>,
    audio: Arc<AvatarFrameState>,
    control: Control,
    output: Output,
}

impl Scene {
    fn load(gpu: &Graphics, config: Config) -> Result<Self> {
        let (commands, inbox) = flume::unbounded();
        let (outbox, events) = flume::unbounded();
        let audio = Arc::new(AvatarFrameState::default());
        let mut control = Control::new(inbox, outbox, audio.clone(), None)?;
        let output = Output {
            key: 0,
            name: "test".into(),
            origin: Vec2::ZERO,
            size: Vec2::splat(512.),
            units_per_logical_pixel: 1.,
            buffer_scale: 1.,
        };
        control.set_output(output.clone());
        commands.send(Request {
            id: Some(1),
            command: Command::Add {
                character: "test".into(),
                config,
            },
        })?;
        let start = Instant::now();
        loop {
            control.tick(Instant::now(), Some(gpu))?;
            let actor = &control.characters[0];
            match &actor.state {
                crate::character::AvatarState::Error(error) => anyhow::bail!("{error}"),
                crate::character::AvatarState::Ready => break,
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
            output,
        })
    }
}

fn capture(gpu: &Graphics, output: &Output, control: &Control) -> Result<Vec<u8>> {
    let format = TextureFormat::Rgba8Unorm;
    let size = Extent3d {
        width: 512,
        height: 512,
        depth_or_array_layers: 1,
    };
    let image = gpu.device.create_texture(&TextureDescriptor {
        label: Some("avatar test image"),
        size,
        format,
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = image.create_view(&TextureViewDescriptor::default());
    let depth = depth(&gpu.device, size.width, size.height);
    let target = Attachments {
        color: &view,
        depth: Some(&depth),
    };
    let mut draws = Frame::new(output, &control.characters, true);
    DrawPass::new(gpu, format).draw(gpu, target, &mut draws, control.time);

    let readback = gpu.device.create_buffer(&BufferDescriptor {
        label: Some("avatar test pixels"),
        size: u64::from(size.width * size.height * 4),
        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        image.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: &readback,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.width * 4),
                rows_per_image: Some(size.height),
            },
        },
        size,
    );
    let submission = gpu.queue.submit([encoder.finish()]);
    let (done, wait) = std::sync::mpsc::sync_channel(1);
    readback.slice(..).map_async(MapMode::Read, move |result| {
        let _closed = done.send(result);
    });
    let _polled = gpu.device.poll(PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(Duration::from_secs(30)),
    })?;
    wait.recv_timeout(Duration::from_secs(1))??;
    let pixels = readback.slice(..).get_mapped_range()?.to_vec();
    readback.unmap();
    Ok(pixels)
}
