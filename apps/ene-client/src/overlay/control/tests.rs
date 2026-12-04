use super::*;
use crate::overlay::{
    core::avatar::{AvatarStatus, CharacterConfig, PlacementChanges},
    desktop::{Output, Placement},
};
use std::{sync::Arc, time::Instant};

struct Harness {
    scene: Control,
    input: flume::Sender<Request>,
    output: flume::Receiver<Event>,
    frame: Arc<AvatarFrameState>,
}

impl Harness {
    fn new() -> Self {
        let (input, requests) = flume::bounded(64);
        let (events, output) = flume::bounded(64);
        let frame = Arc::new(AvatarFrameState::default());
        let mut scene = Control::new(requests, events, frame.clone(), None).unwrap();
        scene.set_output(Output {
            key: 0,
            name: "screen".into(),
            origin: glam::Vec2::ZERO,
            size: glam::Vec2::splat(100.),
            avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
            units_per_logical_pixel: 1.,
            buffer_scale: 1.,
        });
        Self {
            scene,
            input,
            output,
            frame,
        }
    }

    fn batch(&mut self, commands: Vec<Command>) -> Vec<Event> {
        for (id, command) in (1..).zip(commands) {
            self.input
                .send(Request {
                    id: Some(id),
                    command,
                })
                .unwrap();
        }
        self.scene.tick(Instant::now(), None).unwrap();
        self.output
            .try_iter()
            .filter(|event| !matches!(event, Event::Ready))
            .collect()
    }
}

fn add() -> Command {
    Command::Add {
        character: "a".into(),
        config: CharacterConfig::for_model("a.vrm"),
    }
}

#[test]
fn commands_are_ordered_and_invalid_changes_are_atomic() {
    let mut h = Harness::new();
    let config = CharacterConfig {
        playing: false,
        ..CharacterConfig::for_model("b.vrm")
    };
    let replies = h.batch(vec![
        add(),
        Command::Update {
            placement: Default::default(),
            character: "a".into(),
            config: config.clone(),
        },
        Command::Update {
            placement: Default::default(),
            character: "a".into(),
            config: CharacterConfig::for_model("bad"),
        },
    ]);
    assert!(matches!(
        replies.as_slice(),
        [
            Event::Reply {
                id: 1,
                accepted: true
            },
            Event::Reply {
                id: 2,
                accepted: true
            },
            Event::Reply {
                id: 3,
                accepted: false
            },
            Event::Avatar(AvatarEvent::State {
                status: AvatarStatus::Loading,
                ..
            }),
            ..
        ]
    ));
    assert_eq!(h.scene.characters[0].config, config);
    h.batch(vec![Command::Remove {
        character: "a".into(),
    }]);
    assert!(h.scene.characters.is_empty());
}

#[test]
fn updating_size_keeps_the_last_renderer_placement() {
    let mut h = Harness::new();
    h.batch(vec![
        add(),
        Command::Place {
            character: "a".into(),
            monitor: Some("screen".into()),
            position: [10., 20.],
            follow_foreground: false,
        },
        Command::Update {
            character: "a".into(),
            config: CharacterConfig {
                size_percent: 120.,
                ..CharacterConfig::for_model("a.vrm")
            },
            placement: Default::default(),
        },
    ]);
    let resized = &h.scene.characters[0].config;
    assert_eq!(resized.position, Some([10., 20.]));
    assert_eq!(resized.size_percent, 120.);
    for (position, expected) in [(Some([30., 40.]), [30., 40.]), (None, [50., 80.])] {
        h.batch(vec![Command::Update {
            character: "a".into(),
            config: CharacterConfig {
                position,
                ..CharacterConfig::for_model("a.vrm")
            },
            placement: PlacementChanges {
                position: true,
                ..Default::default()
            },
        }]);
        let config = &h.scene.characters[0].config;
        assert_eq!(config.monitor.as_deref(), Some("screen"));
        assert_eq!(config.position, position);
        let placement = Placement::new(config, &h.scene.outputs, 0.).unwrap();
        assert_eq!(placement.origin.to_array(), expected);
    }
}

#[test]
fn closed_command_channel_stops_the_renderer() {
    let mut harness = Harness::new();
    assert_eq!(
        harness.scene.tick(Instant::now(), None).unwrap(),
        Some(false)
    );
    drop(harness.input);
    assert_eq!(harness.scene.tick(Instant::now(), None).unwrap(), None);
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
            config: CharacterConfig::for_model("b.vrm"),
        },
    ]);
    assert_eq!(h.scene.characters[0].id, "a");
    assert_eq!(h.scene.characters[0].lip, 0.42);
    assert_eq!(h.scene.characters[1].id, "b");
    assert_eq!(h.scene.characters[1].lip, 0.);
}
