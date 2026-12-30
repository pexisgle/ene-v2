#![forbid(unsafe_code)]

//! Behaviour tests for the parallel compaction: one chunk at a time, an `Err` for
//! a model that is not there, no duplicates when a chunk arrives twice, the
//! person's own edits winning over the model, what counts as using a memory,
//! Slow Reflection, and the erase that lands while the model is still thinking.

#[path = "mock/host.rs"]
mod mock;

use ene_domain::id::{CompanionId, MessageId};
use ene_plugin_abi::hooks::EraseScope;
use ene_plugin_abi::host::Extension;
use mock::{Case, chunk, memory_id, metadata_of};
use serde_json::{Map, Value, json};

/// A plugin started with one saved setting.
async fn case_with(key: &str, value: Value) -> anyhow::Result<Case> {
    Case::with_settings(Map::from_iter([(key.to_owned(), value)])).await
}

/// A plugin started with `settings` saved.
async fn settings_case(settings: Value) -> anyhow::Result<Case> {
    let settings = settings.as_object().cloned().unwrap_or_default();
    Case::with_settings(settings).await
}

/// The text one rig-core message carries, block by block.
fn message_text(message: &ene_plugin_abi::model::Message) -> String {
    match message {
        ene_plugin_abi::model::Message::System { content } => content.clone(),
        ene_plugin_abi::model::Message::User { content } => content
            .iter()
            .filter_map(|part| part.as_text().map(str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        other => format!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_message_of_a_chunk_reaches_the_model() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // One long message, so a range whose text runs well past what a single
    // request used to keep still arrives whole.
    let long = "星の話をしていた。".repeat(600);
    let input = chunk(
        "ene",
        &[
            ("user", "今日は星がきれいだったね"),
            ("ene", long.as_str()),
            ("user", "また見に行こう"),
        ],
    );
    let ids: Vec<String> = input
        .messages
        .iter()
        .map(|message| message.id.as_str().to_owned())
        .collect();
    case.host.queue_reply("{}");
    case.compact_chunk(input).await?;

    let request = case
        .host
        .seen_requests()
        .into_iter()
        .next()
        .expect("the reflection call");
    let prompt = message_text(&request.messages[1]);
    assert!(
        prompt.contains("今日は星がきれいだったね"),
        "the first message is read"
    );
    assert!(
        prompt.contains("また見に行こう"),
        "the last message is read"
    );
    assert!(
        prompt.contains(&long),
        "a long message is read whole instead of being cut"
    );
    for id in &ids {
        assert!(prompt.contains(id), "message {id} reaches the model");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_the_host_offers_twice_stores_the_same_memory_once() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let input = chunk("ene", &[("user", "犬の散歩が日課になった")]);
    let source = input.messages[0].id.as_str().to_owned();
    let answer = format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6,"source_message_ids":["{source}"]}}]}}"#
    );
    case.host.queue_reply(&answer);
    case.host.queue_reply(&answer);
    case.compact_chunk(input.clone()).await?;
    assert_eq!(case.host.docs().len(), 1);

    // The same chunk again after a crash: the same memory, not a second copy.
    case.compact_chunk(input).await?;
    assert_eq!(
        case.host.docs().len(),
        1,
        "a chunk processed twice adds nothing: {:?}",
        case.host.docs().keys().collect::<Vec<_>>()
    );
    assert_eq!(
        case.host.seen_requests().len(),
        2,
        "the host decides when a chunk is done, so the model is asked again"
    );
    let count = case
        .host
        .kv("reflection/ene")
        .expect("the reflection bookkeeping");
    assert_eq!(count["compaction_count"], json!(2));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_reflection_model_answers_err_and_the_retry_stores_it_once()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.take_language_down();
    let input = chunk("ene", &[("user", "犬の散歩が日課になった")]);
    let error = case
        .compact_chunk(input.clone())
        .await
        .expect_err("a model that is not there must not pretend it reflected");
    assert!(
        error.to_string().contains("the mock model is down"),
        "the failure is the model's own: {error}"
    );
    assert!(
        case.host.docs().is_empty(),
        "nothing is stored for a range that was not reflected"
    );
    assert!(
        case.host.kv("reflection/ene").is_none(),
        "and the range is not counted as settled"
    );

    // The host offers the same chunk again once the model is back.
    case.host.bring_language_up();
    let source = input.messages[0].id.as_str().to_owned();
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6,"source_message_ids":["{source}"]}}]}}"#
    ));
    case.compact_chunk(input.clone()).await?;
    assert_eq!(case.host.docs().len(), 1);

    // And once more after a crash: still one memory.
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6,"source_message_ids":["{source}"]}}]}}"#
    ));
    case.compact_chunk(input).await?;
    assert_eq!(
        case.host.docs().len(),
        1,
        "the retried chunk adds nothing twice"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_answer_is_asked_once_more_and_the_second_one_is_used() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.host.queue_reply("ごめん、うまくまとめられなかった");
    case.host
        .queue_reply(r#"{"memories":[{"text":"散歩が日課","importance":5}]}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert_eq!(
        case.host.seen_requests().len(),
        2,
        "an answer nobody can read is asked for once more"
    );
    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(document.text, "散歩が日課");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_is_still_not_json_after_one_more_ask_finishes_the_compaction()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.queue_reply("ごめん、うまくまとめられなかった");
    case.host.queue_reply("やっぱりまとめられなかった");
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert_eq!(
        case.host.seen_requests().len(),
        2,
        "one more ask, never a loop"
    );
    assert!(
        case.host.docs().is_empty(),
        "an unreadable answer stores nothing"
    );
    assert!(
        case.host.kv("reflection/ene").is_some(),
        "the chunk is settled, so one unreadable chunk cannot block the rest"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_memory_is_replaced_and_no_longer_recalled() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "呼び方は「ぺき」", "importance": 8 }),
    )
    .await;
    let old = memory_id(&case, "呼び方は「ぺき」");
    // A chunk whose own words bring the old memory back, so the model is shown
    // it with its id and may replace it.
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"呼び方は「ぺきさん」","importance":8,"supersedes":["{old}"]}}]}}"#
    ));
    let input = chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]);
    case.compact_chunk(input).await?;

    let documents = case.host.docs();
    assert_eq!(documents.len(), 2, "the replaced memory stays as history");
    assert_eq!(
        metadata_of(&case, &old)["importance"],
        json!(2.0),
        "the replaced memory is lowered to two"
    );
    assert_eq!(
        metadata_of(&case, &old)["replaced"],
        json!(true),
        "and marked as replaced"
    );
    let corrected = memory_id(&case, "呼び方は「ぺきさん」");
    assert_eq!(
        metadata_of(&case, &corrected)["supersedes"],
        json!([old]),
        "the new memory says which one it replaced"
    );
    assert_eq!(
        metadata_of(&case, &corrected)["importance"],
        json!(8.0),
        "the correction keeps its own weight"
    );

    // A replaced memory is not recalled again, however well it matches.
    let tail = case
        .turn("ene", Some("呼び方は「ぺき」でいい？"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(!tail.contains("呼び方は「ぺき」\n"), "{tail}");
    assert!(tail.contains("呼び方は「ぺきさん」"), "{tail}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_id_the_model_was_not_shown_is_ignored() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 8 }),
    )
    .await;
    let hidden = memory_id(&case, "星を見るのが好き");
    // The chunk says nothing about stars, and no turn showed the memory, so the
    // model cannot have meant it.
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"今日は雨だった","importance":4}}],"supersedes":["{hidden}"]}}"#
    ));
    let input = chunk("ene", &[("user", "今日は雨だったね")]);
    case.compact_chunk(input).await?;

    assert_eq!(
        metadata_of(&case, &hidden)["importance"],
        json!(8.0),
        "a memory the model was never shown keeps its weight"
    );
    assert_eq!(metadata_of(&case, &hidden)["replaced"], json!(false));
    let stored = memory_id(&case, "今日は雨だった");
    assert_eq!(
        metadata_of(&case, &stored)["supersedes"],
        json!([]),
        "and no memory claims to have replaced it"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn another_companions_private_memory_is_never_superseded() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("mio"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 8 }),
    )
    .await;
    let private = memory_id(&case, "星を見るのが好き");
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"星を見るのが好きらしい","importance":4}}],"supersedes":["{private}"]}}"#
    ));
    let input = chunk("ene", &[("user", "星を見るのが好きなんだって")]);
    case.compact_chunk(input).await?;

    assert_eq!(
        metadata_of(&case, &private)["importance"],
        json!(8.0),
        "mio keeps its own memory, whatever another companion's answer says"
    );
    assert_eq!(metadata_of(&case, &private)["replaced"], json!(false));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mind_facet_the_person_edits_while_the_model_thinks_wins() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.action(
        "mind.update",
        json!({
            "companion_id": "ene",
            "emotion": "穏やか",
            "relationship": "相棒",
            "tendency": "",
            "interest": "",
            "base_revision": 0
        }),
    )
    .await?;
    let host = case.host.clone();
    case.host.edit_during_next_call(move || {
        host.put_kv(
            "mind/ene",
            json!({
                "companion_id": "ene",
                "emotion": "ちょっと照れている",
                "relationship": "相棒",
                "tendency": "",
                "interest": "",
                "revision": 2,
                "updated_at": "2026-01-01T00:00:00Z"
            }),
        );
        Box::pin(async {})
    });
    case.host
        .queue_reply(r#"{"mind":{"emotion":"嬉しい","interest":"星"}}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case.host.kv("mind/ene").expect("the mind is stored");
    assert_eq!(
        stored["emotion"],
        json!("ちょっと照れている"),
        "the facet the person changed wins over the reflection"
    );
    assert_eq!(
        stored["interest"],
        json!("星"),
        "and the facet they did not change still lands"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_the_person_edits_while_the_model_thinks_wins() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    let host = case.host.clone();
    case.host.edit_during_next_call(move || {
        host.put_kv(
            "premise/companion/ene",
            json!({
                "text": "呼び方は「ぺき」でいい",
                "updated_at": "2026-01-01T00:00:00Z",
                "revision": 2
            }),
        );
        Box::pin(async {})
    });
    case.host
        .queue_reply(r#"{"premise_companion":"呼び方は「ぺきさん」"}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case
        .host
        .kv("premise/companion/ene")
        .expect("the premise memo is stored");
    assert_eq!(
        stored["text"],
        json!("呼び方は「ぺき」でいい"),
        "the person's own edit wins over the reflection"
    );
    assert_eq!(
        stored["revision"],
        json!(2),
        "and its revision is untouched"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_importance_the_person_changes_during_a_compaction_survives() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
    )
    .await;
    let star = memory_id(&case, "星を見るのが好き");
    assert!(
        case.turn("ene", Some("星を見るのが好きだよね"))
            .await
            .dynamic_tail
            .is_some()
    );

    // The settings page weighs the same memory while the reflection is thinking.
    let plugin = case.plugin.clone();
    let weighed = star.clone();
    case.host.edit_during_next_call(move || {
        Box::pin(async move {
            plugin
                .invoke_action(
                    "memory.update",
                    json!({ "id": weighed, "importance": 9.0, "base_revision": 0 }),
                )
                .await
                .expect("the page edit must go through");
        })
    });
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert_eq!(
        metadata_of(&case, &star)["importance"],
        json!(9.0),
        "the weight the person set is not overwritten by the compaction"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_premise_is_not_written_when_sharing_is_off() -> anyhow::Result<()> {
    let case = case_with("shared_policy", json!("none")).await?;
    case.host
        .queue_reply(r#"{"premise_shared":"利用者は東京に住んでいる"}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert!(
        case.host.kv("premise/shared").is_none(),
        "sharing off blocks every shared write, premises included"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shared_premise_another_companion_learns_reaches_the_next_turn() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // `ene` reads its head first, so it holds a cached copy of the shared memo.
    assert_eq!(case.turn("ene", None).await.static_prefix, None);

    case.host
        .queue_reply(r#"{"premise_shared":"利用者は東京に住んでいる"}"#);
    case.compact("mio", &MessageId::new_uuid()).await?;

    let tail = case
        .turn("ene", Some("やあ"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        tail.contains("利用者は東京に住んでいる"),
        "the next turn of another companion picks it up: {tail}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_too_long_for_its_memo_is_merged_by_the_model_once() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let long = "利用者は星の写真を撮るのが好きで、".repeat(120);
    assert!(long.chars().count() > 1_500);
    case.host
        .queue_reply(&json!({ "premise_companion": long }).to_string());
    case.host.queue_reply("利用者は星の写真を撮るのが好き。");
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case
        .host
        .kv("premise/companion/ene")
        .expect("the merged premise");
    assert_eq!(
        stored["text"],
        json!("利用者は星の写真を撮るのが好き。"),
        "the model's merge is stored whole, never an ellipsis"
    );
    assert_eq!(
        case.host.seen_requests().len(),
        2,
        "one merge call, after the reflection"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_the_model_cannot_bring_within_its_limit_keeps_the_old_text() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    let long = "星の写真を撮るのが好きで、".repeat(200);
    case.host
        .queue_reply(&json!({ "premise_companion": long }).to_string());
    case.host.queue_reply(&long);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case
        .host
        .kv("premise/companion/ene")
        .expect("the premise memo is still stored");
    assert_eq!(
        stored["text"],
        json!("呼び方は「ぺき」"),
        "a merge that still does not fit leaves the old memo as it was"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_memory_both_injected_and_used_gets_its_last_access_bumped() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let star = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
        )
        .await;
    assert!(!star.is_error, "{}", star.text);
    let walk = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "remember", "text": "犬の散歩が日課", "importance": 6 }),
        )
        .await;
    assert!(!walk.is_error, "{}", walk.text);
    let star = memory_id(&case, "星を見るのが好き");
    let walk = memory_id(&case, "犬の散歩が日課");

    // The turn recalls only the star, and being recalled is not being used.
    let tail = case
        .turn("ene", Some("星を見るのが好きだよね"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(tail.contains("星を見るのが好き"), "{tail}");
    assert!(!tail.contains("犬の散歩が日課"), "{tail}");
    for id in [&star, &walk] {
        case.host
            .patch_metadata(id, &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }));
    }
    assert_eq!(
        metadata_of(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "injection alone must not move it"
    );

    // The reflection names both, but only the injected one may be marked.
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}","{walk}"]}}"#));
    case.compact("ene", &MessageId::new_uuid()).await?;
    assert_ne!(
        metadata_of(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "a memory that was shown and used is marked"
    );
    assert_eq!(
        metadata_of(&case, &walk)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "a memory the turn never showed stays unmarked"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_none_sharing_policy_keeps_every_extracted_memory_with_its_companion()
-> anyhow::Result<()> {
    let case = case_with("shared_policy", json!("none")).await?;
    case.host.queue_reply(
        r#"{"memories":[{"text":"近所に新しいパン屋ができた","importance":5,"scope":"shared"}]}"#,
    );
    case.compact("ene", &MessageId::new_uuid()).await?;
    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(
        document.companion_id,
        Some(CompanionId::from("ene")),
        "sharing off keeps the memory with its companion"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_default_sharing_policy_keeps_an_objective_fact_shared() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.queue_reply(
        r#"{"memories":[{"text":"近所に新しいパン屋ができた","importance":5,"scope":"shared"}]}"#,
    );
    case.compact("ene", &MessageId::new_uuid()).await?;
    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(
        document.companion_id, None,
        "a shared fact belongs to no one"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reflection_writes_the_repeated_tendencies_into_growth() -> anyhow::Result<()> {
    let case = case_with("slow_reflection_interval", json!(1)).await?;
    case.host.queue_reply("{}");
    let tendencies = (1..=25)
        .map(|index| format!("\"傾向{index}\""))
        .collect::<Vec<_>>()
        .join(",");
    case.host
        .queue_reply(&format!("{{\"growth\":[{tendencies}]}}"));
    case.compact("ene", &MessageId::new_uuid()).await?;

    let growth = case.host.kv("growth/ene").expect("growth was written");
    let items = growth["items"].as_array().expect("the tendencies");
    assert_eq!(items.len(), 20, "growth holds at most twenty tendencies");
    assert_eq!(items[0]["text"], json!("傾向1"));
    assert_eq!(growth["revision"], json!(1));
    assert_eq!(
        case.host.seen_requests().len(),
        2,
        "the reflection, then the slow reflection"
    );
    assert!(
        case.host
            .kv("reflection/ene")
            .is_some_and(|state| state["last_reflection_at"].is_string()),
        "the count remembers when it last reflected"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reflection_runs_after_the_configured_days() -> anyhow::Result<()> {
    let case = settings_case(json!({
        "slow_reflection_interval": 0,
        "slow_reflection_days": 7
    }))
    .await?;
    // The last slow reflection was ten days ago, so the days are up.
    let long_ago = "2020-01-01T00:00:00Z";
    case.host.put_kv(
        "reflection/ene",
        json!({ "compaction_count": 1, "last_reflection_at": long_ago }),
    );
    case.host.queue_reply("{}");
    case.host
        .queue_reply(r#"{"growth":["報告を短くまとめる"]}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let growth = case.host.kv("growth/ene").expect("growth was written");
    assert_eq!(growth["items"][0]["text"], json!("報告を短くまとめる"));

    // The next chunk, moments later, is not due again.
    case.host.queue_reply("{}");
    case.compact("ene", &MessageId::new_uuid()).await?;
    assert_eq!(
        case.host.seen_requests().len(),
        3,
        "the reflection, the slow reflection, and one more reflection"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reflection_that_fails_records_no_time() -> anyhow::Result<()> {
    let case = case_with("slow_reflection_interval", json!(1)).await?;
    case.host.queue_reply("{}");
    // No growth answer is queued: the slow reflection fails.
    case.compact("ene", &MessageId::new_uuid()).await?;
    let state = case.host.kv("reflection/ene").expect("the count");
    assert_eq!(
        state["last_reflection_at"],
        json!(null),
        "only a slow reflection that succeeded records its time"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fenced_answer_is_read_as_json_anyway() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host
        .queue_reply("```json\n{\"memories\":[\"散歩が日課\"]}\n```");
    case.compact("ene", &MessageId::new_uuid()).await?;

    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(document.text, "散歩が日課");
    assert_eq!(
        document.metadata["importance"],
        json!(4.0),
        "a memory without an importance takes the default"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extracted_memory_is_stored_once_and_the_kv_keeps_no_copy() -> anyhow::Result<()> {
    use ene_plugin_abi::descriptor::DataClass;

    let case = Case::new().await?;
    case.host.queue_reply(
        r#"{"memories":[{"text":"星を見るのが好き","importance":7,"source_message_ids":[]}]}"#,
    );
    case.compact("ene", &MessageId::new_uuid()).await?;

    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(
        document.data_class,
        DataClass::Conversation,
        "a memory is conversation data"
    );
    assert_eq!(document.companion_id, Some(CompanionId::from("ene")));
    assert_eq!(
        case.host.kv_keys(),
        vec!["reflection/ene".to_owned()],
        "the memory lives in the index alone, with no second KV copy"
    );
    for key in case.host.kv_keys() {
        assert_eq!(
            case.host.kv_class(&key),
            Some(DataClass::Conversation),
            "{key} is conversation data a history erase removes"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_erase_while_the_model_thinks_writes_nothing_back() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // One of everything the reflection could rewrite, so the test can prove no
    // part of it comes back.
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
    )
    .await;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    case.action(
        "mind.update",
        json!({ "companion_id": "ene", "emotion": "嬉しい", "base_revision": 0 }),
    )
    .await?;
    let star = memory_id(&case, "星を見るのが好き");
    assert!(
        case.turn("ene", Some("星を見るのが好きだよね"))
            .await
            .dynamic_tail
            .is_some()
    );

    // The person erases the history while the reflection model is in flight.
    let plugin = case.plugin.clone();
    case.host.edit_during_next_call(move || {
        Box::pin(async move {
            let input = ene_plugin_abi::hooks::OnHistoryErasedInput {
                scope: EraseScope::All,
                companion_id: None,
            };
            plugin
                .on_history_erased(input)
                .await
                .expect("the erase must go through");
        })
    });
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6}}],
             "mind":{{"emotion":"誇らしい"}},
             "premise_shared":"利用者は東京に住んでいる",
             "premise_companion":"呼び方は「ぺきさん」",
             "used_memory_ids":["{star}"]}}"#
    ));
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert!(
        case.host.docs().is_empty(),
        "no memory of the erased history comes back: {:?}",
        case.host.docs().keys().collect::<Vec<_>>()
    );
    assert_eq!(
        case.host.kv_keys(),
        Vec::<String>::new(),
        "no mind, premise, growth or count is written back"
    );
    let head = case.turn("ene", Some("やあ")).await;
    assert_eq!(
        head.static_prefix, None,
        "the cached head is not rebuilt from the erased records"
    );
    assert_eq!(
        head.dynamic_tail, None,
        "and the tail carries neither the erased mind nor a carried edit"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_companion_deletion_while_the_model_thinks_writes_nothing_back() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
    )
    .await;
    let star = memory_id(&case, "星を見るのが好き");

    let plugin = case.plugin.clone();
    case.host.edit_during_next_call(move || {
        Box::pin(async move {
            let input = ene_plugin_abi::hooks::OnCompanionDeletedInput {
                companion_id: CompanionId::from("ene"),
            };
            plugin
                .on_companion_deleted(input)
                .await
                .expect("the deletion must go through");
        })
    });
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6}}],
             "mind":{{"emotion":"誇らしい"}},
             "premise_companion":"呼び方は「ぺきさん」",
             "used_memory_ids":["{star}"]}}"#
    ));
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert!(
        case.host.docs().is_empty(),
        "the deleted companion's records do not come back"
    );
    assert_eq!(case.host.kv_keys(), Vec::<String>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_erase_generation_move_alone_discards_the_reflection() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let host = case.host.clone();
    // The host moves its own counter, as the kernel does on an erase; the
    // plugin's own epoch stays where it was.
    case.host.edit_during_next_call(move || {
        host.bump_erase_generation();
        Box::pin(async {})
    });
    case.host.queue_reply(
        r#"{"memories":[{"text":"犬の散歩が日課","importance":6}],"premise_shared":"東京"}"#,
    );
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert!(case.host.docs().is_empty(), "the reflection is discarded");
    assert_eq!(case.host.kv_keys(), Vec::<String>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_recalled_before_an_empty_turn_still_counts_as_used() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for text in ["星を見るのが好き", "犬の散歩が日課"] {
        case.tool(
            Some("ene"),
            "memory",
            json!({ "action": "remember", "text": text, "importance": 6 }),
        )
        .await;
    }
    let star = memory_id(&case, "星を見るのが好き");

    // Turn 1 recalls the star; turn 2 recalls nothing at all.
    let first = case
        .turn("ene", Some("星を見るのが好きだよね"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(first.contains("星を見るのが好き"), "{first}");
    let second = case.turn("ene", Some("そういえば")).await;
    assert_eq!(
        second.dynamic_tail, None,
        "the second turn recalls nothing, so it must not wipe the first turn's ids"
    );

    case.host.patch_metadata(
        &star,
        &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }),
    );
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene", &MessageId::new_uuid()).await?;
    assert_ne!(
        metadata_of(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "a memory recalled on an earlier turn of the range is still eligible"
    );

    // The compaction settled the ids, so the next range starts empty.
    case.host.patch_metadata(
        &star,
        &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }),
    );
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene", &MessageId::new_uuid()).await?;
    assert_eq!(
        metadata_of(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "the ids are cleared once they have been compacted"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_premise_the_person_edits_while_the_model_thinks_is_the_one_that_stays()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    let plugin = case.plugin.clone();
    // A turn reads the head, so a correction has to ride the tail.
    case.turn("ene", None).await;
    // The person rewrites the shared memo from the settings page while the
    // reflection is reading.
    case.host.edit_during_next_call(move || {
        Box::pin(async move {
            plugin
                .invoke_action(
                    "memory.update",
                    json!({ "id": "premise/shared", "text": "呼び方は「ぺき」" }),
                )
                .await
                .expect("the person's own edit is accepted");
        })
    });
    case.host
        .queue_reply(r#"{"premise_shared":"呼び方は「ぺきさん」"}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case.host.kv("premise/shared").expect("the memo");
    assert_eq!(
        stored["text"],
        json!("呼び方は「ぺき」"),
        "the person's own memo stands"
    );
    let turn = case.turn("ene", Some("呼び方は？")).await;
    // The next chunk's head is rebuilt from the store, so the person's own memo
    // is what the turn reads, whether it rides the head or the tail.
    let shown = format!(
        "{}{}",
        turn.static_prefix.unwrap_or_default(),
        turn.dynamic_tail.unwrap_or_default()
    );
    assert!(shown.contains("呼び方は「ぺき」"), "{shown}");
    assert!(
        !shown.contains("ぺきさん"),
        "the text that lost the write is never shown: {shown}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mind_the_person_writes_while_the_model_thinks_keeps_its_facets() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let host = case.host.clone();
    // No mind existed when the reflection read, and the person made one meanwhile.
    case.host.edit_during_next_call(move || {
        host.put_kv(
            "mind/ene",
            json!({
                "companion_id": "ene",
                "emotion": "",
                "relationship": "相棒",
                "tendency": "",
                "interest": "",
                "revision": 1,
                "updated_at": "2026-01-05T00:00:00Z"
            }),
        );
        Box::pin(async {})
    });
    case.host
        .queue_reply(r#"{"mind":{"relationship":"弟子","interest":"星"}}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case.host.kv("mind/ene").expect("the mind the person wrote");
    assert_eq!(
        stored["relationship"],
        json!("相棒"),
        "a facet the person set stands, even with nothing to compare it to"
    );
    assert_eq!(
        stored["interest"],
        json!("星"),
        "and a facet they left alone still lands"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_faded_emotion_the_reflection_names_again_comes_back() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let long_ago = "2020-01-01T00:00:00Z";
    case.host.put_kv(
        "mind/ene",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "",
            "interest": "",
            "revision": 1,
            "updated_at": long_ago,
            "emotion_at": long_ago
        }),
    );
    let faded = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(
        faded["emotion"],
        json!(""),
        "an emotion stamped hours ago has faded"
    );

    case.host.queue_reply(r#"{"mind":{"emotion":"嬉しい"}}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let felt = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(
        felt["emotion"],
        json!("嬉しい"),
        "naming the same emotion again is a new feeling, not the old one"
    );
    let stored = case.host.kv("mind/ene").expect("the mind");
    assert_ne!(
        stored["emotion_at"],
        json!(long_ago),
        "and it comes with a clock of its own from now"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reflection_that_names_no_emotion_leaves_a_faded_one_faded() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let long_ago = "2020-01-01T00:00:00Z";
    case.host.put_kv(
        "mind/ene",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "",
            "interest": "",
            "revision": 1,
            "updated_at": long_ago,
            "emotion_at": long_ago
        }),
    );
    case.host.queue_reply(r#"{"mind":{"interest":"星"}}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let stored = case.host.kv("mind/ene").expect("the mind");
    assert_eq!(
        stored["interest"],
        json!("星"),
        "the facet the reflection named lands"
    );
    assert_eq!(
        stored["emotion_at"],
        json!(long_ago),
        "and the faded emotion keeps its own clock"
    );
    let felt = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(felt["emotion"], json!(""), "so it stays gone");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_slow_reflection_that_never_answers_still_settles_the_chunk() -> anyhow::Result<()> {
    let case = case_with("slow_reflection_interval", json!(1)).await?;
    case.host
        .queue_reply(r#"{"memories":[{"text":"犬の散歩が日課","importance":6}]}"#);
    // The slow reflection is asked, and never answers.
    case.host.queue_silence();
    case.compact("ene", &MessageId::new_uuid()).await?;

    assert_eq!(
        case.host.docs().len(),
        1,
        "the chunk's memories are stored once"
    );
    let state = case.host.kv("reflection/ene").expect("the bookkeeping");
    assert_eq!(
        state["compaction_count"],
        json!(1),
        "the count is saved before Slow Reflection starts"
    );
    assert_eq!(
        state["last_reflection_at"],
        json!(null),
        "a slow reflection that never answered records no time"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reflection_runs_after_the_days_counted_from_the_first_chunk() -> anyhow::Result<()> {
    let case = settings_case(json!({
        "slow_reflection_interval": 0,
        "slow_reflection_days": 7
    }))
    .await?;
    // No Slow Reflection ever succeeded, so the days run from the first chunk.
    case.host.put_kv(
        "reflection/ene",
        json!({
            "compaction_count": 3,
            "counting_since": "2020-01-01T00:00:00Z",
            "last_reflection_at": null
        }),
    );
    case.host.queue_reply("{}");
    case.host
        .queue_reply(r#"{"growth":["報告を短くまとめる"]}"#);
    case.compact("ene", &MessageId::new_uuid()).await?;

    let growth = case.host.kv("growth/ene").expect("growth was written");
    assert_eq!(
        growth["items"][0]["text"],
        json!("報告を短くまとめる"),
        "the days count from the first settled chunk, not only from a success"
    );
    let state = case.host.kv("reflection/ene").expect("the bookkeeping");
    assert!(
        state["last_reflection_at"].is_string(),
        "and the success records its own time"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_memory_is_replaced_only_by_one_stored_as_shared() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.seed_memory(
        "shared-name",
        None,
        "呼び方は「ぺき」でいい",
        json!({
            "importance": 8.0,
            "replaced": false,
            "supersedes": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }),
    );
    // A memory of the companion's own cannot take a shared fact away from the
    // other companions.
    case.host.queue_reply(
        r#"{"memories":[{"text":"呼び方は「ぺきさん」でいい","importance":8,"scope":"companion","supersedes":["shared-name"]}]}"#,
    );
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;

    assert_eq!(
        metadata_of(&case, "shared-name")["replaced"],
        json!(false),
        "a shared fact stays where every companion can reach it"
    );
    let own = memory_id(&case, "呼び方は「ぺきさん」でいい");
    assert_eq!(
        metadata_of(&case, &own)["supersedes"],
        json!([]),
        "and nothing claims to have replaced it"
    );

    // A memory stored shared may take its place.
    case.host.queue_reply(
        r#"{"memories":[{"text":"呼び方は「ぺき」と呼ぶ","importance":8,"scope":"shared","supersedes":["shared-name"]}]}"#,
    );
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;

    assert_eq!(
        metadata_of(&case, "shared-name")["replaced"],
        json!(true),
        "a shared memory may replace a shared fact"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_that_merges_two_others_replaces_both() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for (id, text) in [
        ("habit-star", "星を見るのが好き"),
        ("habit-walk", "夜の散歩が日課"),
    ] {
        case.host.seed_memory(
            id,
            Some("ene"),
            text,
            json!({
                "importance": 6.0,
                "replaced": false,
                "supersedes": [],
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "last_accessed_at": "2026-01-01T00:00:00Z"
            }),
        );
    }
    // Two turns show both, so the reflection may merge them into one.
    for text in ["星を見るのが好き", "夜の散歩が日課"] {
        let tail = case
            .turn("ene", Some(text))
            .await
            .dynamic_tail
            .unwrap_or_default();
        assert!(tail.contains(text), "{tail}");
    }

    case.host.queue_reply(
        r#"{"memories":[{"text":"星を見ながら夜の散歩をするのが日課","importance":7,"supersedes":["habit-star","habit-walk"]}]}"#,
    );
    case.compact_chunk(chunk(
        "ene",
        &[("user", "星を見るのが好きで、夜の散歩が日課なんだ")],
    ))
    .await?;

    assert_eq!(
        metadata_of(&case, "habit-star")["replaced"],
        json!(true),
        "the first memory merged away is out of recall"
    );
    assert_eq!(
        metadata_of(&case, "habit-walk")["replaced"],
        json!(true),
        "and so is the second"
    );
    let merged = memory_id(&case, "星を見ながら夜の散歩をするのが日課");
    assert_eq!(
        metadata_of(&case, &merged)["supersedes"],
        json!(["habit-star", "habit-walk"]),
        "the merged memory names both it replaced"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_memory_is_not_shown_to_the_reflection() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for (id, replaced) in [("dead-name", true), ("live-name", false)] {
        case.host.seed_memory(
            id,
            Some("ene"),
            "呼び方は「ぺき」でいい",
            json!({
                "importance": 4.0,
                "replaced": replaced,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            }),
        );
    }
    case.host.queue_reply("{}");
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;

    let prompt = message_text(&case.host.seen_requests()[0].messages[1]);
    assert!(
        !prompt.contains("dead-name"),
        "a replaced memory is history, not a candidate: {prompt}"
    );
    assert!(
        prompt.contains("live-name"),
        "while a memory still in use is offered: {prompt}"
    );
    Ok(())
}
