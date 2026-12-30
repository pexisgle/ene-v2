#![forbid(unsafe_code)]

//! Behaviour tests for the parallel compaction: its idempotency, the person's
//! own edits winning over the model, what counts as using a memory, Slow
//! Reflection, and the erase that lands while the model is still thinking.

#[path = "mock/host.rs"]
mod mock;

use ene_domain::id::{CompanionId, MessageId};
use ene_plugin_abi::hooks::{EraseScope, OnHistoryErasedInput};
use ene_plugin_abi::host::Extension;
use mock::{Case, memory_id, metadata_of};
use serde_json::{Map, Value, json};

/// A plugin started with one saved setting.
async fn case_with(key: &str, value: Value) -> anyhow::Result<Case> {
    Case::with_settings(Map::from_iter([(key.to_owned(), value)])).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_compaction_of_the_same_range_asks_nothing_and_writes_nothing()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.queue_reply(
        r#"{"memories":[{"text":"犬の散歩が日課","importance":6,"source_message_ids":[]}]}"#,
    );
    let end = MessageId::new_uuid();
    case.compact("ene", &end).await?;
    assert_eq!(case.host.docs().len(), 1);
    let asked = case.host.seen_requests().len();

    // No answer is queued: a repeated range must not ask the model at all.
    case.compact("ene", &end).await?;
    assert_eq!(
        case.host.seen_requests().len(),
        asked,
        "an idempotent compaction asks nothing"
    );
    assert_eq!(case.host.docs().len(), 1);
    let watermark = case.host.kv("compact/ene").expect("a watermark");
    assert_eq!(watermark["last_end_message_id"], json!(end.as_str()));
    assert_eq!(watermark["compaction_count"], json!(1));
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
async fn a_mind_the_person_edits_while_the_model_thinks_wins() -> anyhow::Result<()> {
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
        "the person's own edit wins over the reflection"
    );
    assert_eq!(
        stored["interest"],
        json!(""),
        "and the whole record is left"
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
async fn a_superseded_memory_is_lowered_to_two_and_kept_as_history() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "呼び方は「ぺき」", "importance": 8 }),
    )
    .await;
    let old = memory_id(&case, "呼び方は「ぺき」");
    case.host.queue_reply(&format!(
        r#"{{"memories":[{{"text":"呼び方は「ぺきさん」","importance":8}}],"supersedes":[{{"id":"{old}"}}]}}"#
    ));
    case.compact("ene", &MessageId::new_uuid()).await?;

    let documents = case.host.docs();
    assert_eq!(documents.len(), 2, "the replaced memory stays as history");
    assert_eq!(
        documents
            .get(&old)
            .map(|document| document.metadata["importance"].clone()),
        Some(json!(2.0)),
        "the replaced memory is lowered to two"
    );
    let corrected = memory_id(&case, "呼び方は「ぺきさん」");
    assert_eq!(
        metadata_of(&case, &corrected)["importance"],
        json!(8.0),
        "the correction keeps its own weight"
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
            .kv("compact/ene")
            .is_some_and(|state| state["last_reflection_at"].is_string()),
        "the watermark remembers when it last reflected"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_is_not_json_still_finishes_the_compaction() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.queue_reply("ごめん、うまくまとめられなかった");
    let end = MessageId::new_uuid();
    case.compact("ene", &end).await?;

    let watermark = case
        .host
        .kv("compact/ene")
        .expect("the watermark is written");
    assert_eq!(watermark["last_end_message_id"], json!(end.as_str()));
    assert_eq!(case.host.docs().len(), 0);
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
async fn an_unreachable_reflection_model_leaves_the_turn_standing() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.take_language_down();
    let end = MessageId::new_uuid();
    case.compact("ene", &end).await?;
    let watermark = case
        .host
        .kv("compact/ene")
        .expect("the watermark is written");
    assert_eq!(watermark["last_end_message_id"], json!(end.as_str()));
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
        vec!["compact/ene".to_owned()],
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
            let input = OnHistoryErasedInput {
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
        "no mind, premise, growth or watermark is written back"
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
