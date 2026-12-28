//! The pod as a person meets it, against a host that is played here.

use super::{
    testing::{Bench, CHAT, SOON},
    *,
};
use crate::{network::Update, overlay::testing::dark};
use connectrpc::{ConnectError, Response, Router, handler_fn};
use gpui::TestAppContext;
use std::sync::mpsc;
use tokio::runtime::Runtime;
use w::approval_answer::Choice;

/// What the pod says about itself is the most urgent thing that is going on.
#[gpui::test]
fn the_nameplate_says_what_matters_most(cx: &mut TestAppContext) {
    let runtime = Runtime::new().unwrap();
    let _entered = runtime.enter();
    let mut bench = Bench::new(dark(), cx);
    assert_eq!(bench.status(), "接続中");
    bench.connect(&runtime, Router::new());
    assert_eq!(bench.status(), "初期設定");
    bench.set_up();
    assert_eq!(bench.status(), "待機中");
    bench.turn("one", w::Outcome::Running);
    assert_eq!(bench.status(), "返答を考え中");
    bench.snapshot(vec![w::Approval::default()]);
    assert_eq!(bench.status(), "確認待ち");
    bench.told(Update::Disconnected);
    assert_eq!(bench.status(), "未接続");
}

/// A message the host may not have taken waits for the person. It is sent again
/// as the same one, so the host never answers it twice, and what was typed
/// meanwhile stays where it is.
#[gpui::test]
fn a_message_that_did_not_arrive_is_sent_again(cx: &mut TestAppContext) {
    let runtime = Runtime::new().unwrap();
    let _entered = runtime.enter();
    let (sent, taken) = mpsc::channel();
    let send = handler_fn(move |_, request: w::SendRequest| {
        let first = request.text == "おはよう" && sent.send(request).is_ok();
        async move {
            if first {
                return Err(ConnectError::unavailable("busy"));
            }
            Response::ok(w::Receipt::default())
        }
    });
    let mut bench = Bench::new(dark(), cx);
    bench.connect(&runtime, Router::new().route(CHAT, "Send", send));
    bench.set_up();
    bench.write("おはよう");
    bench.cx.simulate_keystrokes("enter");
    assert_eq!(bench.written(), "");
    let unsent = |pod: &Pod| pod.draft.as_ref().is_some_and(|draft| !draft.sending);
    bench.until(unsent);
    bench.write("それから");
    bench.cx.simulate_keystrokes("enter");
    assert_eq!(bench.written(), "それから");
    bench.press_from_field("shift-tab shift-tab");
    let first = taken.recv_timeout(SOON).unwrap();
    assert_eq!(taken.recv_timeout(SOON).unwrap(), first);
}

/// The words of a message that nothing answered come back to be sent again, but
/// never over something the person is writing.
#[gpui::test]
fn words_come_back_only_to_an_empty_field(cx: &mut TestAppContext) {
    let mut bench = Bench::new(dark(), cx);
    for (writing, left) in [("", "聞こえる？"), ("ところで", "ところで")] {
        bench.write(writing);
        bench.happens(w::Message {
            companion_id: "ene".into(),
            turn_id: "one".into(),
            role: w::message::Role::User.into(),
            text: "聞こえる？".into(),
            position: 1,
            ..Default::default()
        });
        bench.happens(w::TurnState {
            companion_id: "ene".into(),
            turn_id: "one".into(),
            outcome: w::Outcome::Failed.into(),
            failure: Some(w::TurnFailure {
                retracted_text: Some("聞こえる？".into()),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        });
        assert_eq!(bench.written(), left);
        bench.cx.simulate_keystrokes("ctrl-a backspace");
    }
}

/// An answer is for the call on the card, and no plugin may act for the person
/// while there is one to answer.
#[gpui::test]
fn an_answer_is_for_the_call_that_is_shown(cx: &mut TestAppContext) {
    let runtime = Runtime::new().unwrap();
    let _entered = runtime.enter();
    let (answered, answers) = mpsc::channel();
    let answer = handler_fn(move |_, answer: w::ApprovalAnswer| {
        let _seen = answered.send(answer);
        async { Response::ok(w::Empty::default()) }
    });
    let mut bench = Bench::new(dark(), cx);
    bench.connect(&runtime, Router::new().route(CHAT, "Answer", answer));
    bench.set_up();
    let awaiting = bench
        .pod
        .read_with(&bench.cx, |pod, _| pod.awaiting.clone());
    assert!(!awaiting.get());
    let card = |id: &str| w::Approval {
        id: id.into(),
        always: Some(w::Rule::default()).into(),
        ..Default::default()
    };
    bench.snapshot(vec![card("first"), card("second")]);
    bench.turn("one", w::Outcome::Running);
    assert!(awaiting.get());
    // Before the field stand the answers: once, no, and always.
    for (keys, choice) in [
        ("shift-tab", Choice::AlwaysAllow),
        ("shift-tab shift-tab", Choice::Deny),
        ("shift-tab shift-tab shift-tab", Choice::Allow),
    ] {
        bench.press_from_field(keys);
        let answer = answers.recv_timeout(SOON).unwrap();
        assert_eq!(
            (answer.id.as_str(), answer.choice.as_known()),
            ("first", Some(choice))
        );
    }
    bench.snapshot(Vec::new());
    assert!(!awaiting.get());
}

/// A desktop that lays its windows side by side gives the pod more room than it
/// takes.
#[gpui::test]
fn a_larger_window_does_not_stretch_the_pod(cx: &mut TestAppContext) {
    let mut bench = Bench::new(dark(), cx);
    bench.cx.simulate_resize(size(px(1600.), px(950.)));
    for (x, written) in [(200., ""), (1400., "a")] {
        let place = point(px(x), px(910.));
        bench.cx.simulate_click(place, gpui::Modifiers::default());
        bench.cx.simulate_input("a");
        assert_eq!(bench.written(), written);
    }
}

/// What is hidden takes neither the keys nor the pointer, and keeps what was
/// being written. It comes back when the person asks for it or picks its window.
#[gpui::test]
fn a_hidden_pod_is_not_there_until_it_is_wanted(cx: &mut TestAppContext) {
    let mut bench = Bench::new(dark(), cx);
    let field = point(px(200.), px(590.));
    bench.write("a");
    for back in [
        (|bench| bench.act(Action::Chat)) as fn(&mut Bench),
        |bench| {
            bench.cx.deactivate_window();
            bench.cx.update(|window, _| window.activate_window());
            bench.cx.run_until_parked();
        },
    ] {
        bench.act(Action::Hide);
        bench.cx.simulate_click(field, gpui::Modifiers::default());
        bench.cx.simulate_input("b");
        assert_eq!(bench.written(), "a");
        back(&mut bench);
        bench.cx.simulate_click(field, gpui::Modifiers::default());
        bench.cx.simulate_keystrokes("end");
        bench.cx.simulate_input("c");
        assert_eq!(bench.written(), "ac");
        bench.cx.simulate_keystrokes("backspace");
    }
}

/// Everything in the menu is there for the keyboard, too. It closes when the
/// person goes on to something else.
#[gpui::test]
fn the_menu_needs_no_mouse(cx: &mut TestAppContext) {
    let mut bench = Bench::new(dark(), cx);
    let open = |bench: &Bench| bench.pod.read_with(&bench.cx, |pod, _| pod.menu.is_some());
    let history = |bench: &Bench| bench.pod.read_with(&bench.cx, |pod, _| pod.history);
    bench.press_from_field("tab tab");
    for shown in [true, false] {
        assert!(open(&bench));
        // Both companions come first.
        bench.cx.simulate_keystrokes("down down down enter");
        assert!(!open(&bench));
        assert_eq!(history(&bench), shown);
        bench.act(Action::Menu("mina".into()));
    }
    assert!(open(&bench));
    bench.cx.deactivate_window();
    assert!(!open(&bench));
}
