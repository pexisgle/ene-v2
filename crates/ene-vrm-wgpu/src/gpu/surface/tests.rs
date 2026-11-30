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
    let character = "test".to_owned();
    commands.send(Request {
        id: Some(1),
        command: Command::Add {
            character: character.clone(),
            config: Config {
                motion: Some(assets.join("vrma/idle-breath.vrma").display().to_string()),
                size_percent: 75.,
                position: Some([256., 480.]),
                ..Config::for_model(assets.join("ENE.vrm").display().to_string())
            },
        },
    })?;
    let start = Instant::now();
    loop {
        control.tick(Instant::now(), Some(&gpu))?;
        let actor = &control.characters[0];
        match &actor.state {
            crate::character::AvatarState::Error(error) => anyhow::bail!("{error}"),
            crate::character::AvatarState::Ready => break,
            _ => {}
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(120),
            "bundled VRM did not load"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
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
