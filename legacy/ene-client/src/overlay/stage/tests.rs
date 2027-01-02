use super::*;
use crate::{
    overlay::{Cast, Gesture, Overlay, Touch, TouchRegion, testing::rehearsal},
    screen::Screen,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// Two characters on two screens. Nothing is drawn, and time passes only when a
/// test has it pass.
struct Scene {
    overlay: Overlay,
    stage: Stage,
    actions: mpsc::UnboundedReceiver<Action>,
    touches: broadcast::Receiver<Touch>,
    now: Instant,
    dir: tempfile::TempDir,
}

/// A screen of 1000 by 800 logical pixels.
fn screen(name: &str, x: f32, unit: f32) -> Output {
    Output {
        name: name.into(),
        origin: Vec2::new(x, 0.),
        size: Vec2::new(1000., 800.) * unit,
        avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
        units_per_logical_pixel: unit,
        buffer_scale: 1.,
    }
}

/// Writes a model that is a triangle with a head 1.5 m above the ground.
fn write_model(dir: &std::path::Path) -> Result<()> {
    let corners = [[0_f32, 0., 0.], [0., 1., 0.], [1., 0., 0.]];
    let bytes = corners.iter().flatten().flat_map(|at| at.to_le_bytes());
    std::fs::write(dir.join("triangle.bin"), bytes.collect::<Vec<u8>>())?;
    let model = serde_json::json!({
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
        "nodes": [{"translation": [0, 1.5, 0], "mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "buffers": [{"byteLength": 36, "uri": "triangle.bin"}],
        "bufferViews": [{"buffer": 0, "byteLength": 36}],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
            "min": [0, 0, 0], "max": [1, 1, 0],
        }],
        "extensions": {"VRMC_vrm": {
            "specVersion": "1.0",
            "humanoid": {"humanBones": {"head": {"node": 0}}},
            "expressions": {"preset": {"happy": {}}},
        }},
    });
    std::fs::write(dir.join("head.vrm"), model.to_string())?;
    Ok(())
}

impl Scene {
    fn new() -> Result<Self> {
        let (overlay, backstage, actions) = rehearsal();
        let touches = backstage.audience.touches.subscribe();
        let mut stage = Stage::new(backstage)?;
        stage.set_output(screen("left", 0., 1.));
        stage.set_output(screen("right", 1000., 2.));
        let dir = tempfile::tempdir()?;
        write_model(dir.path())?;
        let mut scene = Self {
            overlay,
            stage,
            actions,
            touches,
            now: Instant::now(),
            dir,
        };
        scene.cast(&["ene", "rin"])?;
        Ok(scene)
    }

    /// What the scene hears of the screen from now on.
    fn curtain(&mut self) -> watch::Sender<Screen> {
        let (told, screen) = watch::channel(Screen::default());
        self.stage.backstage.screen = screen;
        told
    }

    fn look(&self) -> Look {
        Look {
            model: self.dir.path().join("head.vrm"),
            size: 100.,
            place: Place::default(),
        }
    }

    fn cast(&mut self, ids: &[&str]) -> Result<()> {
        let ids = ids.iter().map(|id| (*id).to_owned());
        let cast: Cast = ids.map(|id| (id, self.look())).collect();
        self.overlay.cast(|_| cast);
        self.settle()
    }

    fn pass(&mut self, seconds: f32) {
        self.now += Duration::from_secs_f32(seconds);
        self.stage.tick(self.now, None);
    }

    /// Waits for everything the characters were given.
    fn settle(&mut self) -> Result<()> {
        let started = Instant::now();
        self.pass(0.);
        while self.stage.actors.iter().any(|a| a.character.loading()) {
            ensure!(started.elapsed() < Duration::from_secs(60), "nothing loads");
            std::thread::sleep(Duration::from_millis(2));
            self.pass(0.);
        }
        self.pass(0.);
        Ok(())
    }

    fn cue(&mut self, id: &str, cue: Cue) -> Result<()> {
        let mut answer: oneshot::Receiver<_> = self.overlay.cue(id, cue);
        self.pass(0.);
        answer.try_recv()?
    }

    fn at(&mut self, x: f32, y: f32, input: Input) {
        self.stage.input("left", Vec2::new(x, y), input);
        self.pass(0.);
    }

    fn character(&mut self, id: &str) -> Result<&Character> {
        let actor = self.stage.actor(id).context("no such character")?;
        Ok(&actor.character)
    }

    fn motion(&self, name: &str) -> Result<Motion> {
        let motion = self.stage.backstage.motions.motion(name);
        Ok(motion.context("no such motion")?.clone())
    }

    /// Whether `id` was given what the state `role` plays.
    fn plays(&mut self, id: &str, role: Role) -> Result<bool> {
        let motion = self.stage.backstage.motions.role(role);
        let path = motion.context("no such role")?.path.clone();
        let given = &self.stage.actor(id).context("no such character")?.given;
        Ok(given.as_ref().is_some_and(|given| given.path == path))
    }
}

fn on(output: &str, x: f32, y: f32) -> Place {
    Place {
        output: Some(output.into()),
        position: Some([x, y]),
    }
}

#[test]
fn everyone_whose_model_loads_appears_and_the_others_are_reported_once() -> Result<()> {
    let mut scene = Scene::new()?;
    let missing = Look {
        model: "missing.vrm".into(),
        ..scene.look()
    };
    let small = Look {
        place: on("right", 100., 700.),
        size: 50.,
        ..scene.look()
    };
    let cast = [("ene", scene.look()), ("mio", missing), ("rin", small)];
    let cast: Cast = cast.map(|(id, look)| (id.into(), look)).into();
    scene.overlay.cast(|_| Cast::new());
    scene.settle()?;
    assert_eq!(*scene.overlay.shown().borrow(), Some([].into()));
    scene.overlay.cast(|_| cast);
    scene.settle()?;
    scene.settle()?;
    let happy = vec!["happy".to_owned()];
    let shown = [("ene".to_owned(), happy.clone()), ("rin".to_owned(), happy)];
    assert_eq!(*scene.overlay.shown().borrow(), Some(shown.into()));
    // 1 m is 320 logical pixels, and the right screen has two for each.
    let heads = [("ene", [500, 160]), ("rin", [1200, 1400 - 480])];
    let heads: Heads = heads.map(|(id, head)| (id.into(), head)).into();
    assert_eq!(*scene.overlay.heads().borrow(), heads);
    assert!(matches!(scene.actions.try_recv()?, Action::AvatarUnavailable(id) if id == "mio"));
    assert!(scene.actions.try_recv().is_err());
    Ok(())
}

#[test]
fn a_character_plays_what_matters_most() -> Result<()> {
    let mut scene = Scene::new()?;
    assert!(scene.plays("ene", Role::Idle)?);
    let sitting = scene.motion("sit_idle")?;
    scene.cue("ene", Cue::Motion(sitting.clone()))?;
    assert_eq!(scene.stage.actors[0].given, Some(sitting.clone()));
    scene.overlay.busy("ene", Some(Role::Thinking));
    scene.pass(0.1);
    assert!(scene.plays("ene", Role::Thinking)?);
    assert!(scene.plays("rin", Role::Idle)?);
    let wave = scene.motion("wave")?;
    scene.cue("ene", Cue::Motion(wave.clone()))?;
    scene.cast(&["ene"])?;
    assert_eq!(scene.stage.actors[0].given, Some(wave.clone()));
    // Being carried comes first, and what it was doing goes on after it.
    scene.at(500., 400., Input::Press);
    scene.at(520., 400., Input::Move);
    assert!(scene.plays("ene", Role::Drag)?);
    scene.at(520., 400., Input::Release);
    assert_eq!(scene.stage.actors[0].given, Some(wave));
    scene.settle()?;
    for _ in 0..30 {
        scene.pass(2.);
    }
    assert!(scene.plays("ene", Role::Thinking)?);
    scene.overlay.busy("ene", None);
    scene.pass(0.1);
    assert_eq!(scene.stage.actors[0].given, Some(sitting));
    Ok(())
}

#[test]
fn a_motion_that_cannot_be_read_gives_way() -> Result<()> {
    let mut scene = Scene::new()?;
    let missing = Motion {
        path: "missing.vrma".into(),
        looping: true,
        resting: false,
    };
    scene.cue("ene", Cue::Motion(missing))?;
    scene.settle()?;
    scene.pass(0.1);
    assert!(scene.plays("ene", Role::Idle)?);
    Ok(())
}

#[test]
fn a_click_is_felt_where_it_lands_and_answered_once() -> Result<()> {
    let mut scene = Scene::new()?;
    scene.cast(&["ene"])?;
    for (x, y, region, reaction) in [
        (510., 170., TouchRegion::Head, Role::HeadPat),
        // The reaction to the first goes on.
        (500., 400., TouchRegion::Body, Role::HeadPat),
    ] {
        scene.at(x, y, Input::Press);
        scene.at(x + 3., y, Input::Move);
        scene.at(x + 3., y, Input::Release);
        let touch = Touch {
            character: "ene".into(),
            gesture: Gesture::Click(region),
        };
        assert_eq!(scene.touches.try_recv()?, touch);
        assert!(matches!(scene.actions.try_recv()?, Action::Select(id) if id == "ene"));
        assert!(scene.plays("ene", reaction)?);
    }
    scene.at(50., 50., Input::Press);
    scene.at(50., 50., Input::Release);
    assert!(scene.touches.try_recv().is_err() && scene.actions.try_recv().is_err());
    Ok(())
}

#[test]
fn a_character_is_carried_from_one_screen_to_another() -> Result<()> {
    let mut scene = Scene::new()?;
    scene.cast(&["ene"])?;
    let drag = |active| Touch {
        character: "ene".into(),
        gesture: Gesture::Drag(active),
    };
    scene.at(500., 400., Input::Press);
    assert!(scene.stage.touchable("left", Vec2::ZERO));
    scene.at(504., 400., Input::Move);
    assert!(scene.touches.try_recv().is_err());
    // The window that was pressed hears of the pointer wherever it goes.
    scene.at(1200., 400., Input::Move);
    assert_eq!(scene.touches.try_recv()?, drag(true));
    assert_eq!(scene.character("ene")?.place, on("right", 100., 440.));
    assert!(scene.actions.try_recv().is_err());
    scene.at(1400., 400., Input::Release);
    assert_eq!(scene.touches.try_recv()?, drag(false));
    let moved = scene.actions.try_recv()?;
    assert!(
        matches!(&moved, Action::Moved { character, place } if character == "ene" && *place == on("right", 200., 440.)),
        "{moved:?}"
    );
    assert!(!scene.stage.touchable("left", Vec2::ZERO));
    // A screen that goes away takes the pointer with it.
    scene.at(500., 400., Input::Press);
    scene.stage.remove_output("right");
    assert!(!scene.stage.holds());
    Ok(())
}

#[test]
fn the_front_character_gets_the_menu_and_the_files() -> Result<()> {
    let mut scene = Scene::new()?;
    scene.at(500., 400., Input::MenuPress);
    scene.at(500., 410., Input::MenuRelease);
    assert!(matches!(scene.actions.try_recv()?, Action::Menu(id) if id == "rin"));
    scene.at(500., 400., Input::MenuPress);
    scene.at(50., 50., Input::MenuRelease);
    assert!(scene.actions.try_recv().is_err());
    scene.at(500., 400., Input::Files(vec!["note.txt".into()]));
    let attached = scene.actions.try_recv()?;
    assert!(
        matches!(&attached, Action::Attach { character, paths } if character == "rin" && paths.len() == 1),
        "{attached:?}"
    );
    Ok(())
}

#[test]
fn a_character_stands_where_it_is_put_until_it_is_put_elsewhere() -> Result<()> {
    let mut scene = Scene::new()?;
    let there = |output: Option<&str>| Cue::Place {
        output: output.map(str::to_owned),
        position: [300., 700.],
    };
    let refused = scene.cue("ene", there(Some("attic"))).expect_err("refused");
    assert!(refused.to_string().contains("left, right"), "{refused}");
    assert!(scene.cue("mio", Cue::Center).is_err());
    assert!(scene.actions.try_recv().is_err());
    scene.cue("ene", there(Some("right")))?;
    // It stays on its screen when none is named, and at its place when it is
    // drawn larger.
    scene.cue("ene", there(None))?;
    let mut larger = scene.look();
    larger.size = 150.;
    scene.overlay.cast(|_| Cast::from([("ene".into(), larger)]));
    scene.pass(0.1);
    let placement = scene.character("ene")?.placement.context("placement")?;
    assert_eq!(placement.origin, Vec2::new(1600., 1400.));
    assert!((placement.scale - 960.).abs() < 0.01);
    scene.cue("ene", Cue::Center)?;
    let mut places = Vec::new();
    while let Ok(Action::Moved { place, .. }) = scene.actions.try_recv() {
        places.push(place);
    }
    let right = on("right", 300., 700.);
    assert_eq!(places, [right.clone(), right, Place::default()]);
    Ok(())
}

#[test]
fn a_neutral_face_is_no_expression() -> Result<()> {
    let mut scene = Scene::new()?;
    for (asked, shown) in [("happy", Some("happy")), (NEUTRAL, None)] {
        scene.cue("ene", Cue::Expression(Some(asked.into())))?;
        assert_eq!(scene.character("ene")?.expression.as_deref(), shown);
    }
    Ok(())
}

#[test]
fn only_the_character_that_is_read_aloud_moves_its_lips() -> Result<()> {
    let mut scene = Scene::new()?;
    let speaker = scene.stage.backstage.speaker.clone();
    speaker.says("ene", 0.5);
    scene.pass(0.1);
    let lips = [scene.character("ene")?.lip, scene.character("rin")?.lip];
    assert_eq!(lips, [0.5, 0.]);
    Ok(())
}

#[test]
fn nothing_goes_on_behind_an_application_that_covers_everything() -> Result<()> {
    let mut scene = Scene::new()?;
    scene.at(500., 400., Input::Press);
    scene.at(600., 400., Input::Move);
    let (time, lively) = (scene.stage.time, scene.stage.interval());
    let screen = scene.curtain();
    screen.send_replace(Screen {
        locked: None,
        covered: true,
    });
    scene.pass(1.);
    assert!(!scene.stage.holds(), "it was put down");
    assert!((scene.stage.time - time).abs() < f32::EPSILON);
    assert!(scene.stage.interval() > lively);
    assert!(!scene.stage.touchable("left", Vec2::new(600., 400.)));
    assert!(scene.overlay.heads().borrow().is_empty());
    screen.send_replace(Screen::default());
    // The time behind it is not made up for.
    scene.pass(1.);
    assert!((scene.stage.time - time).abs() < f32::EPSILON);
    scene.pass(0.5);
    assert!((scene.stage.time - time - 0.5).abs() < 0.01);
    assert!(scene.stage.touchable("left", Vec2::new(600., 400.)));
    Ok(())
}

#[test]
fn a_lock_that_cannot_be_read_stays_as_it_was() -> Result<()> {
    let mut scene = Scene::new()?;
    let screen = scene.curtain();
    for (locked, visible) in [(Some(true), false), (None, false), (Some(false), true)] {
        screen.send_replace(Screen {
            locked,
            covered: false,
        });
        scene.pass(0.1);
        assert_eq!(scene.stage.visible(), visible, "{locked:?}");
    }
    Ok(())
}
