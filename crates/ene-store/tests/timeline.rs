//! The master log, each companion's timeline over it, search, summaries and
//! trailing retraction.

mod support;

use ene_domain::id::{ClientId, CompanionId, TurnId, UtteranceId};
use ene_domain::types::SpeakerKind;
use ene_store::CoreStore;
use ene_store::StoreError;
use ene_store::timeline::{NewMessage, SummaryRecord};
use support::{LATER, NOW, TestResult, add_companion, ids, said, say, texts};

#[tokio::test]
async fn a_companion_timeline_and_the_master_log_read_differently() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let first = say(&store, "hello everyone", &["ene", "mio"]).await?;
    let second = say(&store, "hello ene", &["ene"]).await?;
    let third = support::answer(&store, "ene", "ene answers", &["ene"]).await?;

    let ene = store
        .list_history(Some(&CompanionId::from("ene")), None, None, 10)
        .await?;
    assert_eq!(ene.messages.len(), 3);
    assert_eq!(ene.messages[0].id, first.id);
    assert_eq!(ene.messages[2].id, third.id);
    assert!(!ene.has_more);
    assert_eq!(ene.latest_message_id, Some(third.id.clone()));
    assert_eq!(texts(&store, Some("mio")).await?, ["hello everyone"]);

    let master = store.list_history(None, None, None, 10).await?;
    assert_eq!(master.messages.len(), 3);
    assert_eq!(
        master.messages[0].witness_companion_ids,
        ids(&["ene", "mio"])
    );
    assert_eq!(master.messages[1].witness_companion_ids, ids(&["ene"]));
    assert_eq!(master.messages[2].speaker_kind, SpeakerKind::Companion);

    let page = store.list_history(None, Some(third.seq), None, 1).await?;
    assert_eq!(page.messages[0].id, second.id);
    assert!(page.has_more);
    let oldest = store.list_history(None, Some(second.seq), None, 1).await?;
    assert_eq!(oldest.messages[0].id, first.id);
    assert!(!oldest.has_more);
    let catch_up = store.list_history(None, None, Some(first.seq), 10).await?;
    assert_eq!(catch_up.messages.len(), 2);
    assert!(!catch_up.has_more);
    let limited = store.list_history(None, None, Some(first.seq), 1).await?;
    assert_eq!(limited.messages.len(), 1);
    assert!(limited.has_more);
    Ok(())
}

#[tokio::test]
async fn a_message_roundtrips_with_every_column() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    let message = NewMessage {
        turn_id: Some(TurnId::from("t1")),
        origin_utterance_id: Some(UtteranceId::from("u1")),
        origin_client_id: Some(ClientId::from("desktop")),
        input: Some("voice".to_owned()),
        text: "こんにちは".to_owned(),
        attachments_json: "[{\"blob\":\"b1\"}]".to_owned(),
        interrupted: true,
        internal_tool_json: Some("{\"tool\":\"shell\"}".to_owned()),
        speaker_kind: SpeakerKind::Companion,
        companion_id: Some(CompanionId::from("ene")),
        speaker_name: "ene".to_owned(),
        ..said("")
    };
    let stored = store.append_message(&message, &ids(&["ene"])).await?;
    assert_eq!(stored.text, "こんにちは");
    assert_eq!(stored.input.as_deref(), Some("voice"));
    assert_eq!(stored.attachments_json, "[{\"blob\":\"b1\"}]");
    assert!(stored.interrupted);
    assert_eq!(stored.turn_id, Some(TurnId::from("t1")));
    assert_eq!(stored.origin_utterance_id, Some(UtteranceId::from("u1")));
    assert_eq!(stored.origin_client_id, Some(ClientId::from("desktop")));
    assert_eq!(
        stored.internal_tool_json.as_deref(),
        Some("{\"tool\":\"shell\"}")
    );
    assert_eq!(store.message_seq(&stored.id).await?, Some(stored.seq));
    // Only the person's own utterance makes an utterance id known, once.
    assert!(!store.has_user_utterance(&UtteranceId::from("u1")).await?);
    let mut user = said("予定を確認した");
    user.origin_utterance_id = Some(UtteranceId::from("u1"));
    store.append_message(&user, &ids(&["ene"])).await?;
    assert!(store.has_user_utterance(&UtteranceId::from("u1")).await?);
    assert!(!store.has_user_utterance(&UtteranceId::from("u2")).await?);
    assert!(
        store.append_message(&user, &ids(&["ene"])).await.is_err(),
        "the same utterance is never stored twice"
    );
    Ok(())
}

#[tokio::test]
async fn search_finds_text_only_within_a_companions_timeline() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let hidden = say(&store, "the secret plan is hidden", &["ene"]).await?;
    say(&store, "an ordinary message", &["ene", "mio"]).await?;
    let japanese = say(&store, "明日の予定を確認した。東京駅に着いた。", &["ene"]).await?;
    let ene = CompanionId::from("ene");

    let hits = store
        .search_companion_history(&ene, "secret plan", 10)
        .await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, hidden.id);
    assert_eq!(hits[0].text, "the secret plan is hidden");
    assert_eq!(
        store
            .search_companion_history(&ene, "SECRET", 10)
            .await?
            .len(),
        1
    );
    for query in ["予定", "明日", "東京", "京駅", "予定を確", "東京駅"] {
        let hits = store.search_companion_history(&ene, query, 10).await?;
        assert_eq!(hits.len(), 1, "query {query}");
        assert_eq!(hits[0].id, japanese.id, "query {query}");
    }
    assert_eq!(
        store.search_companion_history(&ene, "猫", 10).await?.len(),
        0
    );
    assert_eq!(
        store
            .search_companion_history(&ene, " 、。", 10)
            .await?
            .len(),
        0
    );
    assert_eq!(
        store
            .search_companion_history(&CompanionId::from("mio"), "secret", 10)
            .await?
            .len(),
        0
    );
    Ok(())
}

#[tokio::test]
async fn only_the_trailing_message_can_be_retracted() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let ene = CompanionId::from("ene");
    let first = say(&store, "first message", &["ene"]).await?;
    let second = say(&store, "second message", &["ene"]).await?;
    let shared = say(&store, "shared message", &["ene", "mio"]).await?;

    assert!(!store.delete_message_if_trailing(&ene, &first.id).await?);
    // The trailing message shared with another companion leaves only this timeline.
    assert!(store.delete_message_if_trailing(&ene, &shared.id).await?);
    assert_eq!(
        texts(&store, Some("ene")).await?,
        ["first message", "second message"]
    );
    assert_eq!(texts(&store, Some("mio")).await?, ["shared message"]);
    assert_eq!(texts(&store, None).await?.len(), 3);
    // The now-trailing message no other companion witnesses leaves the master log too.
    assert!(store.delete_message_if_trailing(&ene, &second.id).await?);
    assert_eq!(
        texts(&store, None).await?,
        ["first message", "shared message"]
    );
    assert_eq!(
        store
            .search_companion_history(&ene, "second", 10)
            .await?
            .len(),
        0
    );
    assert!(!store.delete_message_if_trailing(&ene, &second.id).await?);
    assert!(
        !store
            .delete_message_if_trailing(&CompanionId::from("mio"), &first.id)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn a_summary_saves_only_while_the_history_it_covers_exists() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    let ene = CompanionId::from("ene");
    let first = say(&store, "first message", &["ene"]).await?;
    let second = say(&store, "second message", &["ene"]).await?;
    let summary = SummaryRecord {
        companion_id: ene.clone(),
        up_to_message_id: second.id.clone(),
        up_to_message_seq: second.seq,
        summary_text: "two messages".to_owned(),
        updated_at: NOW.to_owned(),
    };
    store.save_summary(&summary).await?;
    let stored = store.get_summary(&ene).await?.ok_or("summary missing")?;
    assert_eq!(stored.up_to_message_id, second.id);
    assert_eq!(stored.summary_text, "two messages");

    let newer = SummaryRecord {
        up_to_message_id: first.id.clone(),
        up_to_message_seq: first.seq,
        summary_text: "one message".to_owned(),
        updated_at: LATER.to_owned(),
        ..summary.clone()
    };
    store.save_summary(&newer).await?;
    assert_eq!(
        store.get_summary(&ene).await?.ok_or("summary")?.updated_at,
        LATER
    );

    store.erase_conversation_history(Some(&ene)).await?;
    assert!(matches!(
        store.save_summary(&summary).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(store.get_summary(&ene).await?.is_none());
    Ok(())
}
