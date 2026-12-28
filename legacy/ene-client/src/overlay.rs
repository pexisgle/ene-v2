//! The characters on this desktop.
//!
//! One thread draws them, so a compositor or a graphics device that fails never
//! takes the windows with it: the scene is set up again. Who is there and what
//! they are busy with is state that every scene reads for itself. Only a [`Cue`],
//! which happens once, is sent to the scene that runs.

mod avatars;
#[cfg(any(windows, target_os = "linux"))]
mod native;
mod stage;
#[cfg(target_os = "linux")]
mod wayland;

pub(crate) use avatars::Avatars;

use crate::{
    desktop::Action,
    motions::{Catalog, Role},
    screen::ScreenState,
    sound::Speaker,
    state,
};
use anyhow::{Context as _, Result, ensure};
use ene_vrm_wgpu::{Attachment, Motion, Place};
use stage::Stage;
use std::{
    collections::BTreeMap,
    io,
    ops::RangeInclusive,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// How long to wait before a scene that failed is set up again. It doubles each
/// time.
const RETRY: Duration = Duration::from_millis(500);
/// Scenes that may fail in a row before the desktop is told the overlay is gone.
const MAX_FAILURES: u32 = 5;
/// How long a scene must have run for its end not to count with earlier ones.
const STABLE: Duration = Duration::from_secs(10);
/// How long a character may take to answer a cue.
const ANSWER: Duration = Duration::from_secs(8);

/// Who is on this desktop, by companion.
pub(crate) type Cast = BTreeMap<String, Look>;

/// How a character is shown.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Look {
    pub model: PathBuf,
    /// How large it is drawn, in percent.
    pub size: f32,
    /// Where it stands when it appears. From then on it stands where it is put.
    pub place: Place,
}

/// The characters that are drawn, each with the expressions its face can take.
pub(crate) type Shown = BTreeMap<String, Vec<String>>;

/// Where the head of each character is on the desktop.
pub(crate) type Heads = BTreeMap<String, [i32; 2]>;

/// Something a character is asked to do.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Cue {
    Motion(Motion),
    /// `None` is a neutral face, as `neutral` is.
    Expression(Option<String>),
    /// Yaw and pitch in degrees. `None` looks where the motion looks.
    LookAt(Option<[f32; 2]>),
    /// Stands it at logical pixels of an output, or of the one it is on.
    Place {
        output: Option<String>,
        position: [f32; 2],
    },
    /// Seats it on the window in front, right above or below where it stands.
    Sit,
    /// Puts it back to where characters stand by themselves.
    Center,
    /// Shows something with it as `id`, or changes that over `duration` seconds.
    Attach {
        id: String,
        attachment: Attachment,
        duration: f32,
    },
    Detach {
        id: String,
    },
}

impl Cue {
    /// How far to the left and up a character may look, in degrees.
    pub(crate) const YAW: RangeInclusive<f32> = -90.0..=90.0;
    pub(crate) const PITCH: RangeInclusive<f32> = -60.0..=60.0;

    pub(crate) fn look_at(yaw: f32, pitch: f32) -> Result<Self> {
        ensure!(
            Self::YAW.contains(&yaw) && Self::PITCH.contains(&pitch),
            "a gaze has a yaw from -90 to 90 and a pitch from -60 to 60 degrees"
        );
        Ok(Self::LookAt(Some([yaw, pitch])))
    }
}

struct Cued {
    character: String,
    cue: Cue,
    done: oneshot::Sender<Result<()>>,
}

/// The part of a character a click landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TouchRegion {
    Head,
    Body,
}

impl TouchRegion {
    /// The name the host and plugins know it by.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Body => "body",
        }
    }
}

/// Something the pointer did to a character on this desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Touch {
    pub character: String,
    pub gesture: Gesture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gesture {
    Click(TouchRegion),
    /// The character was picked up (`true`) or put down.
    Drag(bool),
}

/// The characters, as the rest of this desktop reaches them.
#[derive(Clone)]
pub(crate) struct Overlay {
    cast: watch::Sender<Cast>,
    busy: watch::Sender<Busy>,
    cues: flume::Sender<Cued>,
    shown: watch::Receiver<Option<Shown>>,
    heads: watch::Receiver<Heads>,
}

/// The companion in the conversation and what it is busy with, if anything.
type Busy = (String, Option<Role>);

/// Where the desktop hears about the characters.
#[derive(Clone)]
pub(crate) struct Audience {
    pub actions: mpsc::UnboundedSender<Action>,
    pub touches: broadcast::Sender<Touch>,
}

impl Audience {
    fn ask(&self, action: Action) {
        let _closed = self.actions.send(action);
    }

    fn touched(&self, character: &str, gesture: Gesture) {
        let _unobserved = self.touches.send(Touch {
            character: character.to_owned(),
            gesture,
        });
    }
}

/// What a scene reads and whom it tells. The next one goes on with the same.
#[derive(Clone)]
struct Backstage {
    cast: watch::Receiver<Cast>,
    busy: watch::Receiver<Busy>,
    cues: flume::Receiver<Cued>,
    motions: Arc<Catalog>,
    speaker: Speaker,
    screen: ScreenState,
    shown: watch::Sender<Option<Shown>>,
    heads: watch::Sender<Heads>,
    audience: Audience,
    stop: CancellationToken,
}

impl Overlay {
    /// Starts drawing, until `stop` is cancelled. The receiver closes once the
    /// thread that draws has ended.
    pub(crate) fn launch(
        motions: Arc<Catalog>,
        speaker: Speaker,
        screen: ScreenState,
        audience: Audience,
        stop: CancellationToken,
    ) -> io::Result<(Self, std::sync::mpsc::Receiver<()>)> {
        let (overlay, backstage) = Self::new(motions, speaker, screen, audience, stop);
        let (ended, joined) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("ene-overlay".into())
            .spawn(move || {
                keep_drawing(&backstage, &runtime, RETRY, draw());
                drop(ended);
            })?;
        Ok((overlay, joined))
    }

    fn new(
        motions: Arc<Catalog>,
        speaker: Speaker,
        screen: ScreenState,
        audience: Audience,
        stop: CancellationToken,
    ) -> (Self, Backstage) {
        let (cast, cast_now) = watch::channel(Cast::new());
        let (busy, busy_now) = watch::channel(Busy::default());
        let (cues, cued) = flume::unbounded();
        let (shown, shown_now) = watch::channel(None);
        let (heads, heads_now) = watch::channel(Heads::new());
        let backstage = Backstage {
            cast: cast_now,
            busy: busy_now,
            cues: cued,
            motions,
            speaker,
            screen,
            shown,
            heads,
            audience,
            stop,
        };
        let overlay = Self {
            cast,
            busy,
            cues,
            shown: shown_now,
            heads: heads_now,
        };
        (overlay, backstage)
    }

    /// Who is drawn now, or `None` while nothing can be.
    pub(crate) fn shown(&self) -> watch::Receiver<Option<Shown>> {
        self.shown.clone()
    }

    /// The characters that are drawn now.
    pub(crate) fn characters(&self) -> Vec<String> {
        let shown = self.shown.borrow();
        shown.iter().flat_map(Shown::keys).cloned().collect()
    }

    pub(crate) fn available(&self) -> bool {
        self.shown.borrow().is_some()
    }

    /// Where the heads are, for the bubble that speaks beside them.
    #[cfg_attr(
        not(any(windows, test)),
        expect(dead_code, reason = "only Windows lets a window stand beside a head")
    )]
    pub(crate) fn heads(&self) -> watch::Receiver<Heads> {
        self.heads.clone()
    }

    /// Changes who is on this desktop, given who is there now.
    fn cast(&self, change: impl FnOnce(&Cast) -> Cast) {
        let next = change(&self.cast.borrow());
        state::set(&self.cast, next);
    }

    /// Says what the companion in the conversation is busy with. The others rest.
    pub(crate) fn busy(&self, companion: &str, role: Option<Role>) {
        state::set(&self.busy, (companion.to_owned(), role));
    }

    /// Asks a character to do something. The answer may be left unread.
    pub(crate) fn cue(&self, character: &str, cue: Cue) -> oneshot::Receiver<Result<()>> {
        let (done, answer) = oneshot::channel();
        let _closed = self.cues.send(Cued {
            character: character.to_owned(),
            cue,
            done,
        });
        answer
    }

    /// Has a character do something, and says why it did not.
    pub(crate) async fn perform(&self, character: &str, cue: Cue) -> Result<()> {
        ensure!(self.available(), "no avatar can be drawn now");
        let answer = tokio::time::timeout(ANSWER, self.cue(character, cue)).await;
        answer
            .context("the avatar did not answer")?
            .context("the avatars are gone")?
    }
}

/// How one scene is drawn from its beginning to its end.
#[cfg(any(windows, target_os = "linux"))]
fn draw() -> impl FnMut(Backstage) -> Result<()> {
    // The process may have only one of these, so every scene takes the same.
    let mut events = None;
    move |backstage| {
        let stage = Stage::new(backstage)?;
        #[cfg(target_os = "linux")]
        if let Some(shell) = wayland::open()? {
            return wayland::run(stage, shell);
        }
        native::run(stage, &mut events)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn draw() -> impl FnMut(Backstage) -> Result<()> {
    |backstage| {
        drop(Stage::new(backstage)?);
        anyhow::bail!("this platform has no avatar overlay")
    }
}

/// Draws one scene after another, until the desktop closes or they keep failing.
fn keep_drawing(
    backstage: &Backstage,
    runtime: &tokio::runtime::Handle,
    retry: Duration,
    mut draw: impl FnMut(Backstage) -> Result<()>,
) {
    let mut failures = 0;
    loop {
        let started = Instant::now();
        let scene = catch_unwind(AssertUnwindSafe(|| draw(backstage.clone())));
        backstage.shown.send_replace(None);
        if backstage.stop.is_cancelled() {
            return;
        }
        let reason = match scene {
            Ok(Ok(())) => "the windows were closed".to_owned(),
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => "drawing them panicked".to_owned(),
        };
        tracing::warn!(reason, "the avatars are not drawn");
        if started.elapsed() >= STABLE {
            failures = 0;
        }
        failures += 1;
        if failures == MAX_FAILURES {
            return backstage.audience.ask(Action::OverlayUnavailable);
        }
        let wait = retry * 2_u32.pow(failures - 1);
        #[expect(
            clippy::disallowed_methods,
            reason = "this thread only draws, and there is nothing to draw now"
        )]
        let _stopped = runtime
            .block_on(async { tokio::time::timeout(wait, backstage.stop.cancelled()).await });
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::screen::Screen;

    /// An overlay whose scene the test plays itself, and what the desktop hears.
    pub(super) fn rehearsal() -> (Overlay, Backstage, mpsc::UnboundedReceiver<Action>) {
        let (actions, asked) = mpsc::unbounded_channel();
        let audience = Audience {
            actions,
            touches: broadcast::channel(32).0,
        };
        let motions = Catalog::load(&crate::motions::testing::repository());
        let (_, screen) = watch::channel(Screen::default());
        let (overlay, backstage) = Overlay::new(
            Arc::new(motions),
            Speaker::new(crate::sound::Ears::deaf()),
            screen,
            audience,
            CancellationToken::new(),
        );
        (overlay, backstage, asked)
    }

    /// An overlay that never draws anything.
    pub(crate) fn dark() -> Overlay {
        rehearsal().0
    }

    /// An overlay that says it draws `character`.
    #[cfg(windows)]
    pub(crate) fn drawing(character: &str) -> Overlay {
        let (overlay, backstage, _) = rehearsal();
        let shown = Shown::from([(character.to_owned(), Vec::new())]);
        backstage.shown.send_replace(Some(shown));
        overlay
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    #[tokio::test]
    async fn a_cue_nobody_can_perform_is_refused_at_once() {
        let refused = dark().perform("ene", Cue::Center).await;
        assert!(refused.is_err_and(|error| error.to_string().contains("drawn now")));
    }

    #[test]
    fn a_scene_that_fails_is_set_up_again_until_it_keeps_failing() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let (overlay, backstage, mut asked) = rehearsal();
        overlay.cast(|_| Cast::from([("ene".into(), look())]));
        let retry = Duration::from_millis(1);
        let mut scenes = 0;
        keep_drawing(&backstage, runtime.handle(), retry, |mut backstage| {
            scenes += 1;
            // Every scene starts with who is there and nobody shown.
            assert!(backstage.cast.has_changed()? && !overlay.available());
            assert!(backstage.cast.borrow_and_update().contains_key("ene"));
            backstage.shown.send_replace(Some(Shown::new()));
            assert_ne!(scenes, 2, "a panic is a failure like the others");
            anyhow::bail!("no compositor")
        });
        assert_eq!(scenes, MAX_FAILURES);
        assert!(matches!(asked.try_recv()?, Action::OverlayUnavailable));
        Ok(())
    }

    #[test]
    fn closing_the_desktop_is_not_a_failure() -> Result<()> {
        let runtime = tokio::runtime::Runtime::new()?;
        let (_overlay, backstage, mut asked) = rehearsal();
        let mut scenes = 0;
        keep_drawing(&backstage, runtime.handle(), RETRY, |backstage| {
            scenes += 1;
            backstage.stop.cancel();
            Ok(())
        });
        assert_eq!(scenes, 1);
        assert!(asked.try_recv().is_err());
        Ok(())
    }

    fn look() -> Look {
        Look {
            model: crate::motions::testing::repository().join("characters/ene/ENE.vrm"),
            size: 100.,
            place: Place::default(),
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires a native display and a functioning graphics adapter"]
    async fn windows_that_were_closed_open_again_with_everybody() -> Result<()> {
        const PATIENCE: Duration = Duration::from_secs(45);
        let (overlay, backstage, _asked) = rehearsal();
        overlay.cast(|_| Cast::from([("ene".into(), look())]));
        let (runtime, stop) = (tokio::runtime::Handle::current(), backstage.stop.clone());
        let (opened, mut scenes) = mpsc::unbounded_channel();
        let drawing = std::thread::spawn(move || {
            let mut draw = draw();
            keep_drawing(&backstage, &runtime, RETRY, |backstage| {
                let stop = backstage.stop.child_token();
                let _done = opened.send(stop.clone());
                draw(Backstage { stop, ..backstage })
            });
        });
        let mut shown = overlay.shown();
        for _ in 0..2 {
            let scene = tokio::time::timeout(PATIENCE, scenes.recv()).await?;
            let there = |shown: &Option<Shown>| {
                let shown = shown.as_ref();
                shown.is_some_and(|shown| shown.contains_key("ene"))
            };
            tokio::time::timeout(PATIENCE, shown.wait_for(there)).await??;
            scene.context("a scene")?.cancel();
        }
        stop.cancel();
        let ended = tokio::task::spawn_blocking(move || drawing.join()).await?;
        assert!(ended.is_ok());
        Ok(())
    }
}
