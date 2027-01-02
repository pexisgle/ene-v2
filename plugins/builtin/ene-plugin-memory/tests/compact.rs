//! The compaction: one chunk at a time, an `Err` for a model that is not there,
//! no duplicate when a chunk arrives twice, the person's own edits winning over
//! the model, Slow Reflection, and the erase that lands while the model is still
//! thinking.

#[path = "support/mod.rs"]
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_domain::safety::Stimulus;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{EraseScope, OnCompanionDeletedInput, OnHistoryErasedInput};
use ene_plugin_abi::host::{
    DeltaSender, Extension, HostContext, HostService, IndexDocument, IndexHit, IndexQuery,
};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
};
use ene_plugin_abi::rpc::{GenerationSender, RpcError, generation_channel};
use ene_plugin_abi::testing::{FakeHost, Responded};
use ene_plugin_memory::MemoryPlugin;
use serde_json::{Map, Value, json};
use support::{
    Case, array, chunk, memory_id, message_text, metadata, only_memory, record, shown, tail,
};

#[tokio::test(flavor = "multi_thread")]
async fn every_message_of_a_chunk_reaches_the_model() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // One long message, so a range whose text runs well past what a single
    // request used to keep still arrives whole.
    let long = "星の話をしていた。".repeat(600);
    let input = chunk(
        "ene",
        &[
            ("user", "星がきれいだったね"),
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

    let prompt = message_text(&case.host.requests()[0].messages[1]);
    assert!(
        prompt.contains("星がきれいだったね"),
        "the first message is read"
    );
    assert!(
        prompt.contains("また見に行こう"),
        "the last message is read"
    );
    assert!(
        prompt.contains(&long),
        "a long message is read whole, never cut"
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
    assert_eq!(case.host.documents().len(), 1);

    // The same chunk again after a crash: the same memory, not a second copy.
    case.compact_chunk(input).await?;
    assert_eq!(
        case.host.documents().len(),
        1,
        "a chunk processed twice adds nothing"
    );
    assert_eq!(
        case.host.requests().len(),
        2,
        "the host decides when a chunk is done"
    );
    let state = record(&case, "reflection/ene");
    assert_eq!(state["compaction_count"], json!(2));
    assert!(
        state["last_reflection_at"].is_string(),
        "the days count from the first chunk"
    );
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
        .expect_err("no model, no reflection");
    assert!(
        error.to_string().contains("the mock model is down"),
        "{error}"
    );
    assert!(case.host.documents().is_empty(), "nothing is stored");
    assert!(
        case.host.get("reflection/ene").is_none(),
        "and the range is not settled"
    );

    // The host offers the same chunk again once the model is back, and once more
    // after a crash: still one memory.
    let source = input.messages[0].id.as_str().to_owned();
    let answer = format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課","importance":6,"source_message_ids":["{source}"]}}]}}"#
    );
    case.host.bring_language_up();
    for _ in 0..2 {
        case.host.queue_reply(&answer);
        case.compact_chunk(input.clone()).await?;
    }
    assert_eq!(
        case.host.documents().len(),
        1,
        "the retried chunk adds nothing twice"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_answer_is_asked_once_more_then_given_up_on() -> anyhow::Result<()> {
    // One unreadable answer is asked once more, and the second one is used.
    let case = Case::new().await?;
    case.host.queue_reply("ごめん、うまくまとめられなかった");
    case.host
        .queue_reply(r#"{"memories":[{"text":"散歩が日課","importance":5}]}"#);
    case.compact("ene").await?;
    assert_eq!(case.host.requests().len(), 2, "never a loop");
    assert_eq!(only_memory(&case).text, "散歩が日課");

    // An answer that stays unreadable stores nothing, and the chunk is settled so
    // one bad chunk cannot block all later learning.
    let case = Case::new().await?;
    case.host.queue_reply("ごめん、うまくまとめられなかった");
    case.host.queue_reply("やっぱりまとめられなかった");
    case.compact("ene").await?;
    assert_eq!(case.host.requests().len(), 2);
    assert!(
        case.host.documents().is_empty(),
        "an unreadable answer stores nothing"
    );
    assert!(
        case.host.get("reflection/ene").is_some(),
        "the chunk is settled"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_memory_is_marked_and_no_longer_recalled() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "呼び方は「ぺき」", 8.0).await;
    let old = memory_id(&case, "呼び方は「ぺき」");
    let answer = format!(
        r#"{{"memories":[{{"text":"呼び方は「ぺきさん」","importance":8,"supersedes":["{old}"]}}]}}"#
    );
    case.host.queue_reply(&answer);
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;

    assert_eq!(
        case.host.documents().len(),
        2,
        "the replaced memory stays as history"
    );
    assert_eq!(
        metadata(&case, &old)["importance"],
        json!(2.0),
        "lowered out of the way"
    );
    assert_eq!(metadata(&case, &old)["replaced"], json!(true));
    let corrected = memory_id(&case, "呼び方は「ぺきさん」");
    assert_eq!(metadata(&case, &corrected)["importance"], json!(8.0));

    // A replaced memory is not recalled again, however well it matches.
    let seen = tail(&case.turn("ene", Some("呼び方は「ぺき」でいい？")).await);
    assert!(!seen.contains("呼び方は「ぺき」\n"), "{seen}");
    assert!(seen.contains("呼び方は「ぺきさん」"), "{seen}");

    // One memory may replace two at once, when a turn showed both.
    for (id, text) in [
        ("habit-star", "星を見るのが好き"),
        ("habit-walk", "夜の散歩が日課"),
    ] {
        case.seed_memory(id, Some("ene"), text);
    }
    for text in ["星を見るのが好き", "夜の散歩が日課"] {
        assert!(
            shown(&case.turn("ene", Some(text)).await).contains(text),
            "{text} is shown"
        );
    }
    case.host.queue_reply(
        r#"{"memories":[{"text":"星を見ながら夜の散歩をするのが日課","importance":7,"supersedes":["habit-star","habit-walk"]}]}"#,
    );
    case.compact_chunk(chunk(
        "ene",
        &[("user", "星を見るのが好きで、夜の散歩が日課なんだ")],
    ))
    .await?;
    for id in ["habit-star", "habit-walk"] {
        assert_eq!(
            metadata(&case, id)["replaced"],
            json!(true),
            "{id} was merged away"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_the_model_may_not_touch_is_never_replaced() -> anyhow::Result<()> {
    // A memory the chunk's own words never brought back, and no turn showed.
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 8.0).await;
    let hidden = memory_id(&case, "星を見るのが好き");
    let reply =
        format!(r#"{{"memories":[{{"text":"今日は雨だった"}}],"supersedes":["{hidden}"]}}"#);
    case.host.queue_reply(&reply);
    case.compact_chunk(chunk("ene", &[("user", "今日は雨だったね")]))
        .await?;
    assert_eq!(
        metadata(&case, &hidden)["replaced"],
        json!(false),
        "a memory never shown"
    );

    // Another companion's private memory.
    let case = Case::new().await?;
    case.remember("mio", "星を見るのが好き", 8.0).await;
    let private = memory_id(&case, "星を見るのが好き");
    let reply =
        format!(r#"{{"memories":[{{"text":"星が好きらしい"}}],"supersedes":["{private}"]}}"#);
    case.host.queue_reply(&reply);
    case.compact_chunk(chunk("ene", &[("user", "星を見るのが好きなんだって")]))
        .await?;
    assert_eq!(
        metadata(&case, &private)["replaced"],
        json!(false),
        "another companion's memory"
    );

    // A shared fact belongs to every companion: only a memory stored shared may
    // take its place.
    let case = Case::new().await?;
    case.seed_memory("shared-name", None, "呼び方は「ぺき」でいい");
    let private = r#"{"memories":[{"text":"呼び方は「ぺきさん」でいい","scope":"companion","supersedes":["shared-name"]}]}"#;
    case.host.queue_reply(private);
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;
    assert_ne!(
        metadata(&case, "shared-name")["replaced"],
        json!(true),
        "replaced privately"
    );
    let shared = r#"{"memories":[{"text":"呼び方は「ぺき」と呼ぶ","scope":"shared","supersedes":["shared-name"]}]}"#;
    case.host.queue_reply(shared);
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;
    assert_eq!(
        metadata(&case, "shared-name")["replaced"],
        json!(true),
        "replaced shared"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_memory_is_not_shown_to_the_reflection() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for (id, replaced) in [("dead-name", true), ("live-name", false)] {
        let metadata = json!({ "importance": 4.0, "replaced": replaced, "created_at": "2026-01-01T00:00:00Z" });
        case.seed_document(id, Some("ene"), "呼び方は「ぺき」でいい", metadata);
    }
    case.host.queue_reply("{}");
    case.compact_chunk(chunk("ene", &[("user", "呼び方は「ぺき」でいい？")]))
        .await?;

    let prompt = message_text(&case.host.requests()[0].messages[1]);
    assert!(
        !prompt.contains("dead-name"),
        "a replaced memory is history: {prompt}"
    );
    assert!(
        prompt.contains("live-name"),
        "a memory still in use is offered: {prompt}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mind_the_person_writes_while_the_model_thinks_is_kept() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let host = case.host.clone();
    // No mind existed when the reflection read, and the person made one meanwhile.
    case.edit_during_next_call(move || {
        host.seed(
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
    case.compact("ene").await?;

    let stored = record(&case, "mind/ene");
    assert_eq!(stored["relationship"], json!("相棒"), "their record stands");
    assert_eq!(stored["interest"], json!(""), "and nothing lands on it");
    assert_eq!(stored["revision"], json!(1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_the_person_edits_while_the_model_thinks_wins() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // A turn reads the head, so a correction has to ride the tail.
    case.turn("ene", None).await;
    let plugin = case.plugin.clone();
    // The person rewrites the shared memo while the reflection is reading.
    case.edit_during_next_call(move || {
        Box::pin(async move {
            plugin
                .invoke_action(
                    "memory.update".to_owned(),
                    json!({ "id": "premise/shared", "text": "呼び方は「ぺき」" }),
                )
                .await
                .expect("the person's own edit is accepted");
        })
    });
    case.host
        .queue_reply(r#"{"premise_shared":"呼び方は「ぺきさん」"}"#);
    case.compact("ene").await?;

    assert_eq!(
        record(&case, "premise/shared")["text"],
        json!("呼び方は「ぺき」"),
        "their memo stands"
    );
    let seen = shown(&case.turn("ene", Some("呼び方は？")).await);
    assert!(seen.contains("呼び方は「ぺき」"), "{seen}");
    assert!(
        !seen.contains("ぺきさん"),
        "the text that lost the write is never shown"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_importance_the_person_changes_during_a_compaction_survives() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 6.0).await;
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
    case.edit_during_next_call(move || {
        Box::pin(async move {
            plugin
                .invoke_action(
                    "memory.update".to_owned(),
                    json!({ "id": weighed, "importance": 9.0, "base_revision": 0 }),
                )
                .await
                .expect("the page edit must go through");
        })
    });
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene").await?;
    assert_eq!(
        metadata(&case, &star)["importance"],
        json!(9.0),
        "the person's weight stands"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_premise_is_not_written_when_sharing_is_off() -> anyhow::Result<()> {
    let case = Case::with(json!({ "shared_policy": "none" })).await?;
    case.host
        .queue_reply(r#"{"premise_shared":"東京に住んでいる"}"#);
    case.compact("ene").await?;
    assert!(
        case.host.get("premise/shared").is_none(),
        "sharing off blocks every shared write"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shared_premise_another_companion_learns_reaches_the_next_turn() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // `ene` reads its head first, so it holds a cached copy of the shared memo.
    assert_eq!(case.turn("ene", None).await.static_prefix, None);
    case.host
        .queue_reply(r#"{"premise_shared":"東京に住んでいる"}"#);
    case.compact("mio").await?;
    let seen = tail(&case.turn("ene", Some("やあ")).await);
    assert!(
        seen.contains("東京に住んでいる"),
        "the next turn picks it up: {seen}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_too_long_for_its_memo_is_merged_once_or_kept_as_it_was() -> anyhow::Result<()> {
    // A memo past its budget is merged by one model call, and stored whole.
    let case = Case::new().await?;
    let long = "利用者は星の写真を撮るのが好きで、".repeat(120);
    case.host
        .queue_reply(&json!({ "premise_companion": long }).to_string());
    case.host.queue_reply("利用者は星の写真を撮るのが好き。");
    case.compact("ene").await?;
    assert_eq!(
        record(&case, "premise/companion/ene")["text"],
        json!("利用者は星の写真を撮るのが好き。")
    );
    assert_eq!(
        case.host.requests().len(),
        2,
        "one merge call, after the reflection"
    );

    // A merge that still does not fit leaves the memo exactly as it was: half a
    // memo reads as a wrong fact.
    let case = Case::new().await?;
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    case.host
        .queue_reply(&json!({ "premise_companion": long }).to_string());
    case.host.queue_reply(&long);
    case.compact("ene").await?;
    assert_eq!(
        record(&case, "premise/companion/ene")["text"],
        json!("呼び方は「ぺき」")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_memory_both_injected_and_used_gets_its_last_access_bumped() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 7.0).await;
    case.remember("ene", "犬の散歩が日課", 6.0).await;
    let star = memory_id(&case, "星を見るのが好き");
    let walk = memory_id(&case, "犬の散歩が日課");

    // The turn recalls only the star, and being recalled is not being used.
    let seen = tail(&case.turn("ene", Some("星を見るのが好きだよね")).await);
    assert!(
        seen.contains("星を見るのが好き") && !seen.contains("犬の散歩が日課"),
        "{seen}"
    );
    for id in [&star, &walk] {
        case.patch_metadata(id, &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }));
    }

    // The reflection names both, but only the injected one may be marked.
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}","{walk}"]}}"#));
    case.compact("ene").await?;
    assert_ne!(
        metadata(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z")
    );
    assert_eq!(
        metadata(&case, &walk)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_recalled_before_an_empty_turn_still_counts_as_used() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 6.0).await;
    let star = memory_id(&case, "星を見るのが好き");

    // Turn 1 recalls the star; turn 2 recalls nothing at all.
    assert!(
        tail(&case.turn("ene", Some("星を見るのが好きだよね")).await).contains("星を見るのが好き")
    );
    assert_eq!(
        case.turn("ene", Some("そういえば")).await.dynamic_tail,
        None
    );

    case.patch_metadata(
        &star,
        &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }),
    );
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene").await?;
    assert_ne!(
        metadata(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "an earlier turn's recall is still eligible"
    );

    // The compaction settled the ids, so the next range starts empty.
    case.patch_metadata(
        &star,
        &json!({ "last_accessed_at": "1999-01-01T00:00:00Z" }),
    );
    case.host
        .queue_reply(&format!(r#"{{"used_memory_ids":["{star}"]}}"#));
    case.compact("ene").await?;
    assert_eq!(
        metadata(&case, &star)["last_accessed_at"],
        json!("1999-01-01T00:00:00Z"),
        "the ids are cleared once they have been compacted"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reflection_writes_the_repeated_tendencies_into_growth() -> anyhow::Result<()> {
    let case = Case::with(json!({ "slow_reflection_interval": 1 })).await?;
    case.host.queue_reply("{}");
    let tendencies = (1..=25)
        .map(|index| format!("\"傾向{index}\""))
        .collect::<Vec<_>>()
        .join(",");
    case.host
        .queue_reply(&format!("{{\"growth\":[{tendencies}]}}"));
    case.compact("ene").await?;

    let growth = record(&case, "growth/ene");
    let items = array(&growth, "items");
    assert_eq!(items.len(), 20, "growth holds at most twenty tendencies");
    assert_eq!(items[0]["text"], json!("傾向1"));
    assert_eq!(growth["revision"], json!(1));
    assert_eq!(
        case.host.requests().len(),
        2,
        "the reflection, then the slow reflection"
    );

    // A slow reflection that fails writes no growth at all.
    let case = Case::with(json!({ "slow_reflection_interval": 1 })).await?;
    case.host.queue_reply("{}");
    case.compact("ene").await?;
    assert!(
        case.host.get("growth/ene").is_none(),
        "a failed reflection writes nothing"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_reflection_runs_after_the_configured_days_then_waits() -> anyhow::Result<()> {
    let case =
        Case::with(json!({ "slow_reflection_interval": 0, "slow_reflection_days": 7 })).await?;
    // The last slow reflection was ten days ago, so the days are up.
    case.seed(
        "reflection/ene",
        json!({ "compaction_count": 1, "last_reflection_at": "2020-01-01T00:00:00Z" }),
    );
    case.host.queue_reply("{}");
    case.host
        .queue_reply(r#"{"growth":["報告を短くまとめる"]}"#);
    case.compact("ene").await?;
    assert_eq!(
        array(&record(&case, "growth/ene"), "items")[0]["text"],
        json!("報告を短くまとめる")
    );

    // The success moved the clock, so the next chunk is not due again.
    case.host.queue_reply("{}");
    case.compact("ene").await?;
    assert_eq!(
        case.host.requests().len(),
        3,
        "the reflection, the slow one, one more reflection"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_slow_reflection_that_never_answers_still_settles_the_chunk() -> anyhow::Result<()> {
    let case = Case::with(json!({ "slow_reflection_interval": 1 })).await?;
    case.host
        .queue_reply(r#"{"memories":[{"text":"犬の散歩が日課"}]}"#);
    case.host.queue_silence();
    let host = case.host.clone();
    let stored = Arc::new(Mutex::new(Vec::new()));
    let seen = stored.clone();
    case.host.respond(move |_request| {
        seen.lock().expect("no panic").push(host.documents().len());
        Box::pin(async { Responded::Queued })
    });
    case.compact("ene").await?;

    assert_eq!(
        *stored.lock().expect("no panic"),
        [0, 1],
        "the chunk's memory is stored before the slow model is asked"
    );
    assert_eq!(case.host.documents().len(), 1);
    assert_eq!(
        record(&case, "reflection/ene")["compaction_count"],
        json!(1),
        "it is settled"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extracted_memory_is_stored_once_and_the_kv_keeps_no_copy() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // A fenced body is still JSON, and a memory that names no importance takes
    // the default one.
    case.host
        .queue_reply("```json\n{\"memories\":[\"散歩が日課\"]}\n```");
    case.compact("ene").await?;

    let memory = only_memory(&case);
    assert_eq!(memory.text, "散歩が日課");
    assert_eq!(
        memory.metadata["importance"],
        json!(4.0),
        "the default importance"
    );
    assert_eq!(
        memory.data_class,
        DataClass::Conversation,
        "a memory is conversation data"
    );
    assert_eq!(memory.companion_id, Some(CompanionId::from("ene")));
    assert_eq!(
        case.host.keys(),
        vec!["reflection/ene".to_owned()],
        "the memory lives in the index alone, with no second KV copy"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_none_sharing_policy_keeps_every_extracted_memory_with_its_companion()
-> anyhow::Result<()> {
    for (policy, owner) in [
        ("none", Some(CompanionId::from("ene"))),
        ("objective_facts", None),
    ] {
        let case = Case::with(json!({ "shared_policy": policy })).await?;
        let reply = r#"{"memories":[{"text":"近所に新しいパン屋ができた","scope":"shared"}]}"#;
        case.host.queue_reply(reply);
        case.compact("ene").await?;
        assert_eq!(only_memory(&case).companion_id, owner, "policy {policy}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_faded_emotion_the_reflection_names_again_comes_back() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let long_ago = "2020-01-01T00:00:00Z";
    case.seed_mind("ene", "嬉しい", "相棒", long_ago);
    assert_eq!(
        case.action("mind.get", json!({ "companion_id": "ene" }))
            .await?["emotion"],
        json!(""),
        "an emotion stamped hours ago has faded"
    );

    // Naming the same emotion again is a new feeling, not the old one.
    case.host.queue_reply(r#"{"mind":{"emotion":"嬉しい"}}"#);
    case.compact("ene").await?;
    assert_eq!(
        case.action("mind.get", json!({ "companion_id": "ene" }))
            .await?["emotion"],
        json!("嬉しい")
    );
    assert_ne!(record(&case, "mind/ene")["emotion_at"], json!(long_ago));

    // A reflection that names no emotion leaves a faded one faded.
    case.seed_mind("ene", "嬉しい", "相棒", long_ago);
    case.host.queue_reply(r#"{"mind":{"interest":"星"}}"#);
    case.compact("ene").await?;
    let stored = record(&case, "mind/ene");
    assert_eq!(stored["interest"], json!("星"), "the facet it named lands");
    assert_eq!(
        stored["emotion_at"],
        json!(long_ago),
        "the faded one keeps its clock"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_erase_while_the_model_thinks_writes_nothing_back() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // One of everything the reflection could rewrite, so the test can prove no
    // part of it comes back.
    case.remember("ene", "星を見るのが好き", 7.0).await;
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    let mind = json!({ "companion_id": "ene", "emotion": "嬉しい", "base_revision": 0 });
    case.action("mind.update", mind).await?;
    let star = memory_id(&case, "星を見るのが好き");
    assert!(
        case.turn("ene", Some("星を見るのが好きだよね"))
            .await
            .dynamic_tail
            .is_some()
    );

    // The person erases the history while the reflection model is in flight.
    let plugin = case.plugin.clone();
    case.edit_during_next_call(move || {
        Box::pin(async move {
            let input = OnHistoryErasedInput {
                scope: EraseScope::All,
                companion_id: None,
            };
            plugin
                .on_history_erased(input)
                .await
                .expect("the erase goes through");
        })
    });
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課"}}],"mind":{{"emotion":"誇らしい"}},
             "premise_shared":"東京に住んでいる","premise_companion":"呼び方は「ぺきさん」",
             "used_memory_ids":["{star}"]}}"#
    ));
    case.compact("ene").await?;

    assert!(
        case.host.documents().is_empty(),
        "no memory of the erased history comes back"
    );
    assert_eq!(
        case.host.keys(),
        Vec::<String>::new(),
        "no record is written back"
    );
    let head = case.turn("ene", Some("やあ")).await;
    assert_eq!(
        head.static_prefix, None,
        "the head is not rebuilt from erased records"
    );
    assert_eq!(
        head.dynamic_tail, None,
        "and the tail carries nothing of them"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_companion_deletion_or_a_host_generation_move_discards_the_reflection()
-> anyhow::Result<()> {
    // A deletion of the companion the chunk was for.
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 7.0).await;
    let star = memory_id(&case, "星を見るのが好き");
    let plugin = case.plugin.clone();
    case.edit_during_next_call(move || {
        Box::pin(async move {
            let input = OnCompanionDeletedInput {
                companion_id: CompanionId::from("ene"),
            };
            plugin
                .on_companion_deleted(input)
                .await
                .expect("the deletion goes through");
        })
    });
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"犬の散歩が日課"}}],"premise_companion":"呼び方は「ぺきさん」",
             "used_memory_ids":["{star}"]}}"#
    ));
    case.compact("ene").await?;
    assert!(
        case.host.documents().is_empty(),
        "the deleted companion's records stay gone"
    );
    assert_eq!(case.host.keys(), Vec::<String>::new());

    // The host's own counter alone is enough: it moves and the plugin's does not.
    let case = Case::new().await?;
    let host = case.host.clone();
    case.edit_during_next_call(move || {
        host.bump_erase_generation();
        Box::pin(async {})
    });
    case.host
        .queue_reply(r#"{"memories":[{"text":"犬の散歩が日課"}],"premise_shared":"東京"}"#);
    case.compact("ene").await?;
    assert!(
        case.host.documents().is_empty(),
        "the reflection is discarded"
    );
    assert_eq!(case.host.keys(), Vec::<String>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_erase_that_lands_between_two_writes_leaves_nothing_behind() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let (sent, erased) = tokio::sync::oneshot::channel();
    let plugin = case.plugin.clone();
    case.host.before_compare_and_set(move || {
        Box::pin(async move {
            let erase = tokio::spawn(async move {
                let input = OnHistoryErasedInput {
                    scope: EraseScope::All,
                    companion_id: None,
                };
                plugin.on_history_erased(input).await
            });
            // Long enough for an erase that does not wait to finish first.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            sent.send(erase).expect("the test waits for the erase");
        })
    });
    case.host.queue_reply(
        r#"{"memories":[{"text":"犬の散歩が日課"}],"mind":{"emotion":"誇らしい"},
            "premise_companion":"呼び方は「ぺきさん」"}"#,
    );
    case.compact("ene").await?;
    erased.await?.await??;

    assert!(case.host.documents().is_empty(), "no memory stays");
    assert_eq!(case.host.keys(), Vec::<String>::new(), "no record stays");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_with_nothing_to_remember_asks_no_embedding_model() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.queue_reply("{}");
    case.compact("ene").await?;
    assert_eq!(case.host.embedding_requests().len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_erase_generation_bump_mid_reflection_interrupts_the_hung_call_without_writing()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    // The reflection model never answers, as a hung model does.
    case.host.queue_silence();
    let session = case.plugin.clone();
    let compacting = tokio::spawn(async move {
        session
            .on_compact(chunk("ene", &[("user", "犬の散歩が日課になった")]))
            .await
    });

    // Wait until the reflection call is actually in flight.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while case.host.model_calls() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the reflection call never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // The person erases the history while the model is still thinking.
    case.host.bump_erase_generation();

    // The stale call is cancelled at once, not when the model would answer.
    let result = tokio::time::timeout(Duration::from_secs(5), compacting)
        .await
        .map_err(|_| anyhow::anyhow!("the compaction did not stop when the generation moved"))??;
    result?;
    assert_eq!(
        case.host.model_calls(),
        1,
        "only the interrupted call was made"
    );
    assert!(
        case.host.documents().is_empty(),
        "nothing of the stale reflection is written"
    );
    assert_eq!(
        case.host.keys(),
        Vec::<String>::new(),
        "and the chunk is not settled either"
    );
    Ok(())
}

/// A host that moves the erase generation on the first storage read after the
/// test arms it: the erase lands while the compaction is reading its snapshot,
/// between the generation it read at the start and the erase watch it arms
/// afterwards.
struct ErasingHost {
    inner: Arc<FakeHost>,
    erasures: GenerationSender,
    erase_on_next_read: AtomicBool,
}

impl HostService for ErasingHost {
    async fn storage_get(&self, key: String) -> Result<Option<Value>, RpcError> {
        if self.erase_on_next_read.swap(false, Ordering::SeqCst) {
            self.erasures
                .send_modify(|generation| *generation = generation.saturating_add(1));
        }
        self.inner.storage_get(key).await
    }

    async fn storage_set(
        &self,
        key: String,
        value: Value,
        data_class: DataClass,
    ) -> Result<(), RpcError> {
        self.inner.storage_set(key, value, data_class).await
    }

    async fn storage_delete(&self, key: String) -> Result<(), RpcError> {
        self.inner.storage_delete(key).await
    }

    async fn storage_compare_and_set(
        &self,
        key: String,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> Result<bool, RpcError> {
        self.inner
            .storage_compare_and_set(key, expected, new, data_class)
            .await
    }

    async fn storage_list(&self, prefix: Option<String>) -> Result<Vec<String>, RpcError> {
        self.inner.storage_list(prefix).await
    }

    async fn model_language(
        &self,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, RpcError> {
        self.inner.model_language(request, delta_tx).await
    }

    async fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, RpcError> {
        self.inner.model_embedding(request).await
    }

    async fn emit_stimulus(&self, stimulus: Stimulus) -> Result<(), RpcError> {
        self.inner.emit_stimulus(stimulus).await
    }

    async fn index_put(&self, document: IndexDocument) -> Result<(), RpcError> {
        self.inner.index_put(document).await
    }

    async fn index_get(&self, id: String) -> Result<Option<IndexDocument>, RpcError> {
        self.inner.index_get(id).await
    }

    async fn index_delete(&self, id: String) -> Result<(), RpcError> {
        self.inner.index_delete(id).await
    }

    async fn index_search(&self, query: IndexQuery) -> Result<Vec<IndexHit>, RpcError> {
        self.inner.index_search(query).await
    }

    async fn host_timezone(&self) -> Result<String, RpcError> {
        self.inner.host_timezone().await
    }
}

/// An erase that lands while the snapshot is read — after the generation was
/// read at the start, before the erase watch is armed — discards the chunk
/// before the model is ever called. Marking the moved generation seen instead
/// would miss it and let the stale reflection run on.
#[tokio::test(flavor = "multi_thread")]
async fn an_erase_that_lands_while_the_snapshot_is_read_discards_the_chunk_before_the_model()
-> anyhow::Result<()> {
    let inner = Arc::new(FakeHost::new());
    let (erasures, receiver) = generation_channel(0);
    let host = Arc::new(ErasingHost {
        inner: Arc::clone(&inner),
        erasures,
        erase_on_next_read: AtomicBool::new(false),
    });
    let (context, _server) = HostContext::serve(host.clone(), None, receiver);
    let session = MemoryPlugin::new().start_session(context, Map::new());

    // The person erases the history with the very first read of the snapshot.
    host.erase_on_next_read.store(true, Ordering::SeqCst);
    session
        .on_compact(chunk("ene", &[("user", "犬の散歩が日課になった")]))
        .await?;

    assert!(
        inner.requests().is_empty(),
        "the stale chunk never reaches the model"
    );
    assert!(
        inner.documents().is_empty(),
        "nothing of the erased history is written back"
    );
    assert_eq!(
        inner.keys(),
        Vec::<String>::new(),
        "and no record is settled either"
    );
    Ok(())
}
