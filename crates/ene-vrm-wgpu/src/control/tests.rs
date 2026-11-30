use super::*;
use crate::{character::Config, desktop::Output};
use ene_client_core::avatar::{AvatarEvent, AvatarStatus};

struct Harness {
    app: App,
    input: flume::Sender<Request>,
    output: flume::Receiver<FrameOutput>,
    frame: Arc<AvatarFrameState>,
}

impl Harness {
    fn new() -> Self {
        let plugins = DefaultPlugins
            .build()
            .disable::<AssetPlugin>()
            .disable::<bevy::render::RenderPlugin>()
            .disable::<bevy::log::LogPlugin>();
        // Workspace tests can enable Bevy's native event loop through feature unification.
        #[cfg(windows)]
        let plugins = if plugins.contains::<bevy_winit::WinitPlugin>() {
            plugins.disable::<bevy_winit::WinitPlugin>()
        } else {
            plugins
        };
        let mut app = App::new();
        app.add_plugins(AssetPlugin {
            unapproved_path_mode: bevy::asset::UnapprovedPathMode::Deny,
            ..default()
        })
        .init_asset::<Shader>()
        .init_asset_loader::<bevy::shader::ShaderLoader>()
        .add_plugins(plugins.set(WindowPlugin {
            primary_window: None,
            exit_condition: bevy::window::ExitCondition::DontExit,
            ..default()
        }))
        .register_asset_loader(bevy::image::ImageLoader::new(
            bevy::image::CompressedImageFormats::NONE,
        ))
        .add_plugins((
            bevy::extract::sync_world::SyncWorldPlugin::<bevy::render::RenderApp>::default(),
            ene_vrm::VrmPlugin,
            crate::character::setup,
            crate::desktop::setup,
        ));
        let (input, commands) = flume::bounded(64);
        let (events, output) = flume::bounded(64);
        let frame = Arc::new(AvatarFrameState::default());
        setup(
            &mut app,
            commands,
            Control {
                output: events,
                rate: FrameRate::Idle,
                obscured: false,
            },
            frame.clone(),
        );
        app.world_mut().spawn(Output {
            name: "screen".into(),
            origin: Vec2::ZERO,
            size: Vec2::splat(100.),
            units_per_logical_pixel: 1.,
        });
        app.finish();
        app.cleanup();
        Self {
            app,
            input,
            output,
            frame,
        }
    }

    fn batch(&mut self, commands: Vec<Command>) -> Vec<FrameOutput> {
        for (id, command) in (1..).zip(commands) {
            self.input
                .send(Request {
                    id: Some(id),
                    command,
                })
                .unwrap();
        }
        self.app.update();
        self.output
            .try_iter()
            .filter(|event| !matches!(event, FrameOutput::Ready))
            .collect()
    }
}

fn add() -> Command {
    Command::Add {
        character: "a".into(),
        config: Config::for_model("a.vrm"),
    }
}

fn view(message: &FrameOutput) -> &RendererSnapshot {
    let FrameOutput::Reply {
        result: Ok(Some(snapshot)),
        ..
    } = message
    else {
        panic!("expected a snapshot, got {message:?}");
    };
    snapshot
}

#[test]
fn commands_are_ordered_and_invalid_changes_are_atomic() {
    let messages = Harness::new().batch(vec![
        add(),
        Command::Set {
            character: "a".into(),
            config: Config {
                playing: false,
                ..Config::for_model("a.vrm")
            },
        },
        Command::Get {},
        Command::Set {
            character: "a".into(),
            config: Config::for_model("bad"),
        },
        Command::Get {},
        Command::Remove {
            character: "a".into(),
        },
        Command::Get {},
    ]);
    let config = &view(&messages[2]).characters[0].config;
    assert!(!config.playing);
    assert_eq!(config.monitor.as_deref(), Some("screen"));
    assert_eq!(config.position, Some([50., 80.]));
    assert!(matches!(
        &messages[3],
        FrameOutput::Reply {
            id: 4,
            result: Err(_)
        }
    ));
    assert_eq!(view(&messages[2]), view(&messages[4]));
    assert_eq!(view(&messages[6]).characters, []);
    assert!(matches!(
        &messages[7],
        FrameOutput::Event(AvatarEvent::State {
            status: AvatarStatus::Loading,
            ..
        })
    ));
}

#[test]
fn updating_size_keeps_the_last_renderer_placement() {
    let messages = Harness::new().batch(vec![
        add(),
        Command::Place {
            character: "a".into(),
            monitor: Some("screen".into()),
            position: [10., 20.],
            follow_foreground: false,
        },
        Command::Update {
            character: "a".into(),
            config: Config::for_model("a.vrm").with_scale(120.),
            placement: Default::default(),
        },
        Command::Get {},
        Command::Update {
            character: "a".into(),
            config: Config {
                position: Some([30., 40.]),
                ..Config::for_model("a.vrm")
            },
            placement: ene_client_core::avatar::PlacementChanges {
                position: true,
                ..Default::default()
            },
        },
        Command::Get {},
        Command::Update {
            character: "a".into(),
            config: Config::for_model("a.vrm"),
            placement: ene_client_core::avatar::PlacementChanges {
                position: true,
                ..Default::default()
            },
        },
        Command::Get {},
    ]);
    let resized = &view(&messages[3]).characters[0].config;
    assert_eq!(resized.position, Some([10., 20.]));
    assert_eq!(resized.size_percent, 120.);
    let moved = &view(&messages[5]).characters[0].config;
    assert_eq!(moved.position, Some([30., 40.]));
    assert_eq!(moved.monitor.as_deref(), Some("screen"));
    let reset = &view(&messages[7]).characters[0].config;
    assert_eq!(reset.position, Some([50., 80.]));
    assert_eq!(reset.monitor.as_deref(), Some("screen"));
}

#[test]
fn closed_command_channel_stops_the_renderer() {
    let mut harness = Harness::new();
    harness.app.update();
    assert_eq!(harness.app.should_exit(), None);
    drop(harness.input);
    harness.app.update();
    assert_eq!(harness.app.should_exit(), Some(AppExit::Success));
}

#[test]
fn shared_audio_amplitude_updates_only_the_speaking_avatar() {
    let mut h = Harness::new();
    h.frame.set_speaker("a");
    h.frame.set_amplitude(0.42);
    let _replies = h.batch(vec![
        add(),
        Command::Add {
            character: "b".into(),
            config: Config::for_model("b.vrm"),
        },
    ]);
    let messages = h.batch(vec![Command::Get {}]);
    let mut characters = view(&messages[0]).characters.iter();
    assert!(
        characters.any(|character| (character.character.as_str(), character.lip) == ("a", 0.42))
    );
    let b = view(&messages[0])
        .characters
        .iter()
        .find(|character| character.character == "b")
        .unwrap();
    assert_eq!(b.lip, 0.);
}
