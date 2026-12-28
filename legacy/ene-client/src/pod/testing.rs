//! A pod to try, against a host that is played here.

use super::*;
use crate::{
    desktop,
    network::{Update, testing},
    overlay::Overlay,
};
use connectrpc::{Response, Router, handler_fn};
use gpui::{TestAppContext, VisualTestContext};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio_util::task::AbortOnDropHandle;
use w::event::Payload;

pub(super) const CHAT: &str = "ene.host.v2.ChatService";
/// Long after the host has answered.
pub(super) const SOON: Duration = Duration::from_secs(5);

/// A pod on a desktop of its own, which has heard of ene and mina.
pub(super) struct Bench {
    pub pod: Entity<Pod>,
    host: Entity<Host>,
    pub cx: VisualTestContext,
    /// The host, once there is one to talk with.
    served: Option<AbortOnDropHandle<()>>,
    _folder: tempfile::TempDir,
}

/// What the bubble of a companion is tried with.
#[cfg(windows)]
impl Bench {
    /// Opens another window of the same desktop.
    pub(super) fn open<V: Render>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
    ) -> (AnyWindowHandle, Entity<V>) {
        floated(&mut self.cx, build)
    }

    pub(super) fn reply(&mut self, turn: &str, text: &str) {
        self.happens(w::TextDelta {
            companion_id: "ene".into(),
            turn_id: turn.into(),
            change: Some(w::text_delta::Change::Text(text.into())),
            ..Default::default()
        });
    }

    pub(super) fn wait(&mut self, time: Duration) {
        self.cx.executor().advance_clock(time);
        self.cx.run_until_parked();
    }
}

impl Bench {
    pub(super) fn new(overlay: Overlay, cx: &mut TestAppContext) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let host = cx.update(|cx| {
            crate::ui::init(cx).unwrap();
            desktop::testing::desk(overlay, folder.path(), cx)
        });
        let (window, pod) = floated(cx, |window, cx| Pod::new(Awaited::default(), window, cx));
        let mut bench = Self {
            pod,
            host,
            cx: VisualTestContext::from_window(window, cx),
            served: None,
            _folder: folder,
        };
        bench.snapshot(Vec::new());
        bench
    }

    pub(super) fn told(&mut self, update: Update) {
        self.host
            .update(&mut self.cx, |host, cx| host.apply(update, cx));
        self.cx.run_until_parked();
    }

    pub(super) fn happens(&mut self, payload: impl Into<Payload>) {
        self.told(Update::Event(w::Event {
            payload: Some(payload.into()),
            ..Default::default()
        }));
    }

    /// Connects to a host where nothing was said yet, and which answers what
    /// `router` does.
    pub(super) fn connect(&mut self, runtime: &Runtime, router: Router) {
        let nothing =
            handler_fn(|_, _: w::HistoryRequest| async { Response::ok(w::History::default()) });
        let router = router.route(CHAT, "GetHistory", nothing);
        let (clients, served) = runtime.block_on(testing::host(router)).unwrap();
        self.served = Some(served);
        // Its answers come from threads the test does not run.
        self.cx.executor().allow_parking();
        self.told(Update::Connected {
            clients: Box::new(clients),
            sees: false,
        });
    }

    pub(super) fn snapshot(&mut self, approvals: Vec<w::Approval>) {
        let companions = ["ene", "mina"].map(|id| w::Companion {
            id: id.into(),
            name: id.into(),
            ..Default::default()
        });
        self.happens(w::Snapshot {
            companions: companions.into(),
            approvals,
            ..Default::default()
        });
    }

    /// Gives every companion a model to talk with.
    pub(super) fn set_up(&mut self) {
        let model = w::ModelSelection {
            role: w::model_selection::Role::Dialogue.into(),
            connection_id: "one".into(),
            model: "one".into(),
            ..Default::default()
        };
        self.happens(w::Settings {
            assignments: Some(w::Assignments {
                models: vec![model],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
    }

    pub(super) fn turn(&mut self, turn: &str, outcome: w::Outcome) {
        self.happens(w::TurnState {
            companion_id: "ene".into(),
            turn_id: turn.into(),
            outcome: outcome.into(),
            ..Default::default()
        });
    }

    /// Waits for the host, which answers in its own time.
    pub(super) fn until(&mut self, reached: impl Fn(&Pod) -> bool) {
        let asked = std::time::Instant::now();
        loop {
            self.cx.run_until_parked();
            if self.pod.read_with(&self.cx, |pod, _| reached(pod)) {
                return;
            }
            assert!(asked.elapsed() < SOON, "the host does not answer");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn act(&mut self, action: Action) {
        let pod = self.pod.clone();
        self.cx.update(|window, cx| {
            pod.update(cx, |pod, cx| pod.act(action, window, cx));
        });
    }

    pub(super) fn write(&mut self, text: &str) {
        self.act(Action::Chat);
        self.cx.simulate_input(text);
    }

    pub(super) fn written(&self) -> String {
        self.pod.read_with(&self.cx, Pod::typed)
    }

    /// Goes from the field where `keys` lead and presses Enter there.
    pub(super) fn press_from_field(&mut self, keys: &str) {
        self.act(Action::Chat);
        self.cx.simulate_keystrokes(keys);
        self.cx.simulate_keystrokes("enter");
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        self.cx.simulate_event(gpui::KeyUpEvent { keystroke });
    }

    pub(super) fn status(&self) -> &'static str {
        self.pod
            .read_with(&self.cx, |pod, cx| Status::of(pod, cx).word())
    }
}

fn floated<V: Render>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> (AnyWindowHandle, Entity<V>) {
    let bounds = gpui::Bounds::new(gpui::Point::default(), SIZE);
    let opening = cx.update(|cx| floating::open("test", bounds, true, cx, build));
    let opened = cx.foreground_executor().block_test(opening);
    cx.run_until_parked();
    opened.unwrap()
}
