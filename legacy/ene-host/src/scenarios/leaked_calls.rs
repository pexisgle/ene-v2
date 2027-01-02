//! A tool call the model wrote as words, instead of calling the tool.
//!
//! The words are never taken for an answer: the model is asked again without
//! them, and one that cannot do better is reported as what it is.

use crate::{
    testing::{Reply, Scripted, TestHost, lines, until},
    work::runs,
};
use anyhow::Result;
use ene_rpc::{self as w, ErrorReason, model_selection::Role};

/// The bar the leak is written with, which is hard to tell from `|` in a source
/// file.
const BAR: char = '\u{FF5C}';

/// The answer the work model of a real run wrote: two bars on each side of the
/// name, no separator, and a space before each tag.
fn leaked_call() -> String {
    concat!(
        "<||DSML|| calls>\n",
        "<||DSML|| invoke name=\"device__plugin_computer-use_get_window_state\">\n",
        "<||DSML|| parameter name=\"pid\" string=\"false\">28444</||DSML|| parameter>\n",
        "</||DSML|| invoke>\n",
        "</||DSML|| calls>",
    )
    .replace('|', &BAR.to_string())
}

/// Has the work model answer `replies`, and waits for the run it works on to
/// end.
async fn worked(models: &Scripted, replies: [Reply; 2]) -> Result<w::WorkRun> {
    models.answer(Role::Work, replies);
    let host = TestHost::with(models, &[Role::Work]).await?;
    host.work("press ctrl+n").await?;
    until(async || {
        let runs = host.call(async |actor| runs::all(&mut *actor.db.acquire().await?).await);
        let run = runs.await?.remove(0);
        let open = run.state == w::WorkState::Running || run.state == w::WorkState::Queued;
        Ok((!open).then_some(run))
    })
    .await
}

#[tokio::test]
async fn work_asks_again_and_reports_the_answer_that_follows() -> Result<()> {
    let models = Scripted::start().await?;
    let done = "ホットキーを押しました。";
    let ended = worked(&models, [Reply::say(leaked_call()), Reply::say(done)]).await?;
    assert_eq!(ended.state, w::WorkState::Completed);
    assert_eq!(ended.report, done);
    let asked = models.asked(Role::Work);
    assert_eq!(asked.len(), 2);
    let again = asked[1].body.to_string();
    assert!(again.contains("Call the tool through the tool interface"));
    assert!(!again.contains(BAR), "the leak was handed back: {again}");
    Ok(())
}

#[tokio::test]
async fn work_that_leaks_twice_fails_and_says_why() -> Result<()> {
    let models = Scripted::start().await?;
    let leaks = [Reply::say(leaked_call()), Reply::say(leaked_call())];
    let ended = worked(&models, leaks).await?;
    assert_eq!(ended.state, w::WorkState::Failed);
    let why = crate::error::reject(ErrorReason::CallAsText).to_string();
    assert!(ended.report.contains(&why), "{}", ended.report);
    assert!(!ended.report.contains(BAR), "{}", ended.report);
    assert_eq!(models.asked(Role::Work).len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_dialogue_takes_the_leak_back_and_shows_the_answer_that_follows() -> Result<()> {
    const REQUEST: &str = "新しいタブを開いて";
    const ANSWER: &str = "新しいタブを開きました。";
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [Reply::say(leaked_call()), Reply::say(ANSWER)],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.say(REQUEST).await?;
    let watched = host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    assert_eq!(watched.text, ANSWER, "the leak stayed on the screen");
    let journal = host.journal().await?;
    assert_eq!(
        lines(&journal),
        [("user", REQUEST), ("assistant", ANSWER)],
        "the leak was kept"
    );
    Ok(())
}
