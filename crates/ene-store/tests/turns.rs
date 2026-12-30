//! Turns, their steps, and what a restart does with the ones still running.

mod support;

use ene_domain::id::{ClientId, CompanionId, TurnId, UtteranceId};
use ene_store::CoreStore;
use ene_store::StoreError;
use ene_store::turns::{TurnEnding, TurnStepKind};
use support::{LATER, NOW, TestResult, add_companion, answering, new_turn, say, step, texts};

/// One turn ending with `state` and nothing else.
fn ending(turn_id: &str, state: &str) -> TurnEnding {
    TurnEnding {
        turn_id: TurnId::from(turn_id),
        state: state.to_owned(),
        failure_reason: None,
        ended_at: LATER.to_owned(),
        step: None,
        reply: None,
    }
}

#[tokio::test]
async fn a_turn_roundtrips_with_its_steps_in_order() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    let ene = CompanionId::from("ene");
    let said = say(&store, "hello", &["ene"]).await?;
    let turn = answering("t1", "ene", &said);
    let turn = ene_store::turns::NewTurn {
        input_json: "{\"role\":\"user\"}".to_owned(),
        local_only: true,
        utterance_id: Some(UtteranceId::from("u1")),
        client_id: Some(ClientId::from("desktop")),
        ..turn
    };
    store.create_turn(&turn).await?;
    store
        .append_turn_step(&step("t1", 1, TurnStepKind::Response))
        .await?;
    store
        .append_turn_step(&step("t1", 2, TurnStepKind::ToolResult))
        .await?;
    store.end_turn(&ending("t1", "completed")).await?;

    let turns = store.list_turns_with_steps(&ene, None).await?;
    assert_eq!(turns.len(), 1);
    let (record, steps) = &turns[0];
    assert_eq!(record.id, TurnId::from("t1"));
    assert_eq!(record.cause_label.as_deref(), Some("murmur"));
    assert_eq!(record.utterance_id, Some(UtteranceId::from("u1")));
    assert_eq!(record.client_id, Some(ClientId::from("desktop")));
    assert_eq!(
        record.after_seq, said.seq,
        "the turn comes after its message"
    );
    assert_eq!(record.message_id, Some(said.id.clone()));
    assert!(record.local_only);
    assert_eq!(record.state, "completed");
    assert_eq!(record.ended_at.as_deref(), Some(LATER));
    let kinds: Vec<TurnStepKind> = steps.iter().map(|step| step.kind).collect();
    assert_eq!(
        kinds,
        [
            TurnStepKind::Input,
            TurnStepKind::Response,
            TurnStepKind::ToolResult
        ]
    );
    assert_eq!(steps[0].position, 0);
    assert_eq!(steps[0].parts_json, "{\"role\":\"user\"}");
    assert_eq!(steps[2].position, 2);

    assert!(matches!(
        store.end_turn(&ending("ghost", "completed")).await,
        Err(StoreError::NotFound(_))
    ));
    Ok(())
}

#[tokio::test]
async fn a_turn_whose_reply_cannot_be_saved_stays_open_with_no_step() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    let ene = CompanionId::from("ene");
    let said = say(&store, "よく聞こえなかった", &["ene"]).await?;
    store.create_turn(&answering("t1", "ene", &said)).await?;
    let taken = support::answer(&store, "ene", "先に言っておく", &["ene"]).await?;
    let duplicate = support::said("あとで言うね");
    let duplicate = ene_store::timeline::NewMessage {
        id: taken.id.clone(),
        ..duplicate
    };
    let mut end = ending("t1", "completed");
    end.step = Some(step("t1", 1, TurnStepKind::Response));
    end.reply = Some((duplicate, support::ids(&["ene"])));
    assert!(
        store.end_turn(&end).await.is_err(),
        "a reply that cannot be inserted fails the whole end"
    );

    let turns = store.list_turns_with_steps(&ene, None).await?;
    let (record, steps) = &turns[0];
    assert_eq!(record.state, "thinking", "the turn was not closed");
    assert!(record.ended_at.is_none(), "the turn is still open");
    assert_eq!(steps.len(), 1, "no step was written behind the reply");
    assert_eq!(
        texts(&store, Some("ene")).await?,
        ["よく聞こえなかった", "先に言っておく"],
        "nothing of the failed end reached the timeline"
    );
    Ok(())
}

#[tokio::test]
async fn listing_orders_by_sequence_and_only_for_its_companion() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let ene = CompanionId::from("ene");
    store.create_turn(&new_turn("t0", "ene")).await?;
    assert_eq!(
        store.list_turns_with_steps(&ene, None).await?[0]
            .0
            .after_seq,
        0
    );
    let first = say(&store, "ひとつめ", &["ene"]).await?;
    let second = say(&store, "ふたつめ", &["ene", "mio"]).await?;
    store.create_turn(&answering("t2", "ene", &second)).await?;
    store.create_turn(&answering("t1", "ene", &first)).await?;
    store.create_turn(&answering("t3", "mio", &second)).await?;
    store.create_turn(&new_turn("t4", "ene")).await?;

    let all = store.list_turns_with_steps(&ene, None).await?;
    let listed: Vec<&str> = all.iter().map(|(turn, _)| turn.id.as_str()).collect();
    assert_eq!(listed, ["t0", "t1", "t2", "t4"]);
    assert_eq!(all[3].0.after_seq, second.seq);
    let since = store.list_turns_with_steps(&ene, Some(second.seq)).await?;
    let listed: Vec<&str> = since.iter().map(|(turn, _)| turn.id.as_str()).collect();
    assert_eq!(listed, ["t2", "t4"]);
    assert_eq!(
        store
            .list_turns_with_steps(&CompanionId::from("mio"), None)
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn recovery_takes_back_what_a_running_turn_never_answered() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for companion in ["ene", "mio", "shizuku"] {
        add_companion(&store, companion).await?;
    }
    // Nobody answered this one, so it goes back to the person and leaves every timeline.
    let unanswered = say(&store, "まだ返事のない話", &["ene", "mio"]).await?;
    store
        .create_turn(&answering("t1", "ene", &unanswered))
        .await?;
    store
        .create_turn(&answering("t2", "mio", &unanswered))
        .await?;
    let started = say(&store, "話し始めた話", &["shizuku"]).await?;
    store
        .create_turn(&answering("t3", "shizuku", &started))
        .await?;
    store
        .append_turn_step(&step("t3", 1, TurnStepKind::Response))
        .await?;
    store.end_turn(&ending("t3", "completed")).await?;

    assert_eq!(store.recover_running_turns(LATER).await?, 2);
    for companion in ["ene", "mio"] {
        assert_eq!(
            texts(&store, Some(companion)).await?,
            Vec::<String>::new(),
            "{companion} no longer holds the unanswered message"
        );
    }
    assert_eq!(texts(&store, None).await?, ["話し始めた話"]);
    let ene = store
        .list_turns_with_steps(&CompanionId::from("ene"), None)
        .await?;
    assert_eq!(ene[0].0.state, "failed");
    assert_eq!(
        ene[0].0.failure_reason.as_deref(),
        Some("host restarted"),
        "a turn nobody closed says why"
    );
    assert_eq!(ene[0].0.ended_at.as_deref(), Some(LATER));
    assert_eq!(store.recover_running_turns(NOW).await?, 0);
    Ok(())
}

#[tokio::test]
async fn recovery_leaves_a_message_another_companion_answered_with_silence() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let shared = say(&store, "ふたりとも聞いた話", &["ene", "mio"]).await?;
    // A silent answer leaves no message behind, so the person's words still trail.
    store.create_turn(&answering("t1", "ene", &shared)).await?;
    store
        .append_turn_step(&step("t1", 1, TurnStepKind::Response))
        .await?;
    store.end_turn(&ending("t1", "completed")).await?;
    store.create_turn(&answering("t2", "mio", &shared)).await?;

    assert_eq!(store.recover_running_turns(LATER).await?, 1);
    for companion in ["ene", "mio"] {
        assert_eq!(
            texts(&store, Some(companion)).await?,
            ["ふたりとも聞いた話"],
            "{companion} still holds it"
        );
    }
    Ok(())
}
