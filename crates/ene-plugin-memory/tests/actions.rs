#![forbid(unsafe_code)]

//! Behaviour tests for the standard `memory.v1` and `skill.v1` actions the
//! settings screen drives, including the typed failures it acts on.

#[path = "mock/host.rs"]
mod mock;

use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::host::IndexDocument;
use mock::{Case, memory_id, metadata_of};
use serde_json::{Map, Value, json};

/// One memory's index document, when it is still stored.
fn document(case: &Case, id: &str) -> IndexDocument {
    match case.host.docs().get(id) {
        Some(document) => document.clone(),
        None => panic!("the memory {id} is no longer stored"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_list_pages_through_every_kind_it_was_asked_for() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for index in 1..=3 {
        case.tool(
            Some("ene"),
            "memory",
            json!({
                "action": "remember",
                "text": format!("思い出{index}"),
                "importance": 5
            }),
        )
        .await;
    }
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "利用者は東京に住んでいる" }),
    )
    .await?;

    let first = case.action("memory.list", json!({ "limit": 2 })).await?;
    assert_eq!(first["items"].as_array().map(Vec::len), Some(2));
    let cursor = first["next_cursor"]
        .as_str()
        .expect("a second page exists")
        .to_owned();
    let second = case
        .action("memory.list", json!({ "limit": 2, "cursor": cursor }))
        .await?;
    assert_eq!(second["items"].as_array().map(Vec::len), Some(2));
    assert_ne!(
        second["items"][0]["id"], first["items"][0]["id"],
        "the second page carries on where the first stopped"
    );

    let premise = case
        .action("memory.list", json!({ "kind": "premise_shared" }))
        .await?;
    let items = premise["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!("premise/shared"));
    assert_eq!(items[0]["text"], json!("利用者は東京に住んでいる"));
    assert_eq!(items[0]["kind"], json!("premise_shared"));

    let growth = case
        .action("memory.list", json!({ "kind": "growth" }))
        .await?;
    assert_eq!(
        growth["items"].as_array().map(Vec::len),
        Some(0),
        "nothing grew yet, so the page is empty"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_list_finds_a_companions_growth_tendencies() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.put_kv(
        "growth/ene",
        json!({
            "items": [
                { "id": "g1", "text": "少し砕けた口調になる", "updated_at": "2026-01-02T00:00:00Z" },
                { "id": "g2", "text": "報告を短くまとめる", "updated_at": "2026-01-03T00:00:00Z" }
            ],
            "updated_at": "2026-01-03T00:00:00Z",
            "revision": 1
        }),
    );
    let page = case
        .action("memory.list", json!({ "kind": "growth" }))
        .await?;
    let items = page["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["text"], json!("報告を短くまとめる"));
    assert_eq!(items[0]["id"], json!("growth/ene/g2"));
    assert_eq!(items[0]["companion_id"], json!("ene"));

    let searched = case
        .action("memory.list", json!({ "kind": "growth", "query": "口調" }))
        .await?;
    assert_eq!(
        searched["items"].as_array().map(Vec::len),
        Some(1),
        "the query keeps only the tendency that holds it"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_update_moves_one_memory_and_answers_its_new_revision() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 5 }),
    )
    .await;
    let id = memory_id(&case, "星を見るのが好き");

    let updated = case
        .action(
            "memory.update",
            json!({
                "id": id,
                "text": "星を見るのが好きで、写真も撮る",
                "importance": 8,
                "base_revision": 0
            }),
        )
        .await?;
    assert_eq!(updated["text"], json!("星を見るのが好きで、写真も撮る"));
    assert_eq!(updated["importance"], json!(8.0));
    assert_eq!(updated["revision"], json!(1));
    assert_eq!(updated["kind"], json!("episodic"));
    assert_eq!(updated["companion_id"], json!("ene"));

    // A stale revision is the conflict the screen retries from.
    let error = case
        .action_error(
            "memory.update",
            json!({ "id": id, "text": "別の話", "base_revision": 0 }),
        )
        .await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_update_names_the_field_that_broke_and_the_item_that_is_gone() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 5 }),
    )
    .await;
    let id = memory_id(&case, "星を見るのが好き");

    let error = case
        .action_error("memory.update", json!({ "id": id, "importance": 12.0 }))
        .await;
    match error {
        ActionError::InvalidInput { field, .. } => {
            assert_eq!(field.as_deref(), Some("importance"));
        }
        other => panic!("expected an input error, got {other:?}"),
    }

    let error = case
        .action_error(
            "memory.update",
            json!({ "id": "no-such-memory", "text": "幻" }),
        )
        .await;
    assert!(matches!(error, ActionError::NotFound(_)), "{error:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_premise_memo_freezes_the_cached_head_and_carries_the_change()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.action(
        "memory.update",
        json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺき」" }),
    )
    .await?;
    let head = case
        .turn("ene", None)
        .await
        .static_prefix
        .expect("a cached head");

    let updated = case
        .action(
            "memory.update",
            json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺきさん」", "base_revision": 1 }),
        )
        .await?;
    assert_eq!(updated["revision"], json!(2));
    assert_eq!(updated["kind"], json!("premise_companion"));

    let turn = case.turn("ene", None).await;
    assert_eq!(
        turn.static_prefix.as_deref(),
        Some(head.as_str()),
        "an edited premise never rewrites the cached head mid-conversation"
    );
    assert!(
        turn.dynamic_tail
            .unwrap_or_default()
            .contains("呼び方は「ぺきさん」"),
        "the correction rides in the tail"
    );

    let error = case
        .action_error(
            "memory.update",
            json!({ "id": "premise/companion/ene", "text": "別の呼び方", "base_revision": 1 }),
        )
        .await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_delete_takes_a_memory_a_premise_and_a_tendency_and_is_idempotent()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 5 }),
    )
    .await;
    let id = memory_id(&case, "星を見るのが好き");
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "利用者は東京に住んでいる" }),
    )
    .await?;
    case.host.put_kv(
        "growth/ene",
        json!({
            "items": [{ "id": "g1", "text": "少し砕けた口調になる", "updated_at": "" }],
            "updated_at": "",
            "revision": 1
        }),
    );

    for target in [
        id.clone(),
        "premise/shared".to_owned(),
        "growth/ene/g1".to_owned(),
    ] {
        let answer = case
            .action("memory.delete", json!({ "id": target }))
            .await?;
        assert_eq!(answer, Value::Null);
        // The second delete of the same item is a quiet no-op.
        let again = case
            .action("memory.delete", json!({ "id": target }))
            .await?;
        assert_eq!(again, Value::Null);
    }

    assert!(case.host.docs().is_empty(), "the memory is gone");
    assert!(case.host.kv("premise/shared").is_none(), "the memo is gone");
    let growth = case.host.kv("growth/ene").expect("growth is still there");
    assert_eq!(growth["items"].as_array().map(Vec::len), Some(0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mind_update_is_an_optimistic_lock_on_the_revision() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let written = case
        .action(
            "mind.update",
            json!({ "companion_id": "ene", "emotion": "嬉しい", "base_revision": 0 }),
        )
        .await?;
    assert_eq!(written["revision"], json!(1));
    assert_eq!(written["emotion"], json!("嬉しい"));
    assert_eq!(written["relationship"], json!(""));

    let error = case
        .action_error(
            "mind.update",
            json!({ "companion_id": "ene", "emotion": "静か", "base_revision": 0 }),
        )
        .await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );

    let updated = case
        .action(
            "mind.update",
            json!({
                "companion_id": "ene",
                "relationship": "相棒",
                "interest": "星",
                "base_revision": 1
            }),
        )
        .await?;
    assert_eq!(updated["revision"], json!(2));
    assert_eq!(updated["emotion"], json!("嬉しい"), "absent facets stay");
    assert_eq!(updated["relationship"], json!("相棒"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_action_is_a_not_found_and_a_broken_request_names_no_field() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    let error = case.action_error("memory.explode", json!({})).await;
    assert!(matches!(error, ActionError::NotFound(_)), "{error:?}");

    let error = case
        .action_error("memory.list", json!({ "kind": "not-a-kind" }))
        .await;
    match error {
        ActionError::InvalidInput { field, .. } => assert_eq!(field, None),
        other => panic!("expected an input error, got {other:?}"),
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn set_importance_refuses_another_companions_private_memory() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let stored = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "remember", "text": "星を見るのが好き", "importance": 5 }),
        )
        .await;
    assert!(!stored.is_error, "{}", stored.text);
    let id = memory_id(&case, "星を見るのが好き");

    // Another companion may not weigh a memory that is not its own.
    let refused = case
        .tool(
            Some("mio"),
            "memory",
            json!({ "action": "set_importance", "memory_id": id, "importance": 0 }),
        )
        .await;
    assert!(refused.is_error, "{}", refused.text);
    assert_eq!(
        metadata_of(&case, &id)["importance"],
        json!(5.0),
        "the owner's memory keeps its weight"
    );

    // Its owner may, and so may anyone with a shared memory.
    let changed = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "set_importance", "memory_id": id, "importance": 9 }),
        )
        .await;
    assert!(!changed.is_error, "{}", changed.text);
    assert_eq!(metadata_of(&case, &id)["importance"], json!(9.0));

    let shared = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "remember", "text": "近所にパン屋ができた", "scope": "shared", "importance": 4 }),
        )
        .await;
    assert!(!shared.is_error, "{}", shared.text);
    let shared = memory_id(&case, "近所にパン屋ができた");
    let weighed = case
        .tool(
            Some("mio"),
            "memory",
            json!({ "action": "set_importance", "memory_id": shared, "importance": 6 }),
        )
        .await;
    assert!(!weighed.is_error, "{}", weighed.text);
    assert_eq!(metadata_of(&case, &shared)["importance"], json!(6.0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_memorys_text_moves_or_clears_its_embedding() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 5 }),
    )
    .await;
    let id = memory_id(&case, "星を見るのが好き");
    let before = document(&case, &id);
    let vector = before.embedding.clone().expect("the memory was embedded");
    assert_eq!(before.embedding_space_id.as_deref(), Some("mock-space"));

    // A rewritten text gets a vector of the new words, not the old one.
    case.action(
        "memory.update",
        json!({ "id": id, "text": "星を見るのが好きで、写真も撮る", "base_revision": 0 }),
    )
    .await?;
    let after = document(&case, &id);
    let moved = after.embedding.clone().expect("the memory was re-embedded");
    assert_ne!(
        moved, vector,
        "the old vector does not describe the new text"
    );
    assert_eq!(
        moved,
        vec!["星を見るのが好きで、写真も撮る".chars().count() as f32, 1.0],
        "the embedding is recomputed from the new text"
    );

    // With no embedding model answering, the stale vector is cleared so the
    // full-text side ranks the memory instead.
    case.host.take_embedding_down();
    case.action(
        "memory.update",
        json!({ "id": id, "text": "星の写真を撮るのが好き", "base_revision": 1 }),
    )
    .await?;
    let cleared = document(&case, &id);
    assert_eq!(cleared.text, "星の写真を撮るのが好き");
    assert_eq!(cleared.embedding, None, "no stale vector is left behind");
    assert_eq!(cleared.embedding_space_id, None);

    // An edit that leaves the text alone keeps the vector it has.
    let untouched = case
        .action(
            "memory.update",
            json!({ "id": id, "importance": 7.0, "base_revision": 2 }),
        )
        .await?;
    assert_eq!(untouched["importance"], json!(7.0));
    assert_eq!(document(&case, &id).embedding, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mind_facet_cleared_with_an_empty_value_goes_away() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.action(
        "mind.update",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "interest": "星",
            "base_revision": 0
        }),
    )
    .await?;

    let cleared = case
        .action(
            "mind.update",
            json!({ "companion_id": "ene", "interest": "", "base_revision": 1 }),
        )
        .await?;
    assert_eq!(cleared["interest"], json!(""), "an empty facet clears it");
    assert_eq!(cleared["emotion"], json!("嬉しい"), "the others stay");
    assert_eq!(cleared["relationship"], json!("相棒"));
    assert_eq!(cleared["revision"], json!(2));

    // An absent facet still preserves what is there.
    let kept = case
        .action(
            "mind.update",
            json!({ "companion_id": "ene", "relationship": "親友", "base_revision": 2 }),
        )
        .await?;
    assert_eq!(kept["emotion"], json!("嬉しい"));
    assert_eq!(kept["relationship"], json!("親友"));

    // And the prompt stops showing the cleared facet.
    let tail = case
        .turn("ene", None)
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(!tail.contains("関心"), "the cleared facet is gone: {tail}");
    assert!(tail.contains("感情"), "{tail}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_list_reads_every_memory_past_the_first_page() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // More memories than one page of the index holds, written straight into the
    // index so the test costs no model call.
    for index in 0..250 {
        case.host.seed_memory(
            &format!("memory-{index:03}"),
            Some("ene"),
            &format!("思い出{index}"),
            json!({ "importance": 5.0, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z" }),
        );
    }

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = case
            .action(
                "memory.list",
                json!({ "kind": "episodic", "limit": 100, "cursor": cursor.clone() }),
            )
            .await?;
        for item in page["items"].as_array().expect("items") {
            seen.push(item["id"].as_str().expect("an id").to_owned());
        }
        match page["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(
        seen.len(),
        250,
        "every memory is listed, whatever the index page size"
    );
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 250, "and no memory is listed twice");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_that_does_not_fit_is_refused_with_its_limit_instead_of_cut() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.action(
        "memory.update",
        json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺき」" }),
    )
    .await?;
    let too_long = "星の写真を撮るのが好きで、".repeat(200);

    let error = case
        .action_error(
            "memory.update",
            json!({ "id": "premise/companion/ene", "text": too_long, "base_revision": 1 }),
        )
        .await;
    match error {
        ActionError::InvalidInput { field, message } => {
            assert_eq!(field.as_deref(), Some("text"));
            assert!(message.contains("1500"), "{message}");
        }
        other => panic!("expected an input error, got {other:?}"),
    }
    assert_eq!(
        case.host.kv("premise/companion/ene").expect("the memo")["text"],
        json!("呼び方は「ぺき」"),
        "and the memo is left exactly as it was"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_addition_that_would_overflow_a_context_memo_answers_its_text_and_limit()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    let first = "このリポジトリは just test で検証する。".repeat(75);
    let written = case
        .tool(
            Some("ene"),
            "context_memory",
            json!({ "action": "add", "scope": "C:/work/ene", "text": first }),
        )
        .await;
    assert!(!written.is_error, "{}", written.text);

    let overflow = case
        .tool(
            Some("ene"),
            "context_memory",
            json!({ "action": "add", "scope": "C:/work/ene", "text": "あ".repeat(600) }),
        )
        .await;
    assert!(overflow.is_error, "{}", overflow.text);
    assert!(
        overflow.text.contains("2000"),
        "the answer names the limit: {}",
        overflow.text
    );
    assert!(
        overflow.text.contains(&first),
        "and holds the current text to rewrite: {}",
        overflow.text
    );
    assert!(
        overflow.text.contains("replace"),
        "and says how to replace all of it: {}",
        overflow.text
    );

    // The whole text can then be replaced in one call.
    let stored = case.host.kv("context/C:/work/ene").expect("the memo");
    let replaced = case
        .tool(
            Some("ene"),
            "context_memory",
            json!({
                "action": "replace",
                "scope": "C:/work/ene",
                "old_text": stored["text"].as_str().expect("the text"),
                "new_text": "このリポジトリは just test で検証する"
            }),
        )
        .await;
    assert!(!replaced.is_error, "{}", replaced.text);
    assert_eq!(
        case.host.kv("context/C:/work/ene").expect("the memo")["text"],
        json!("このリポジトリは just test で検証する")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_note_too_long_for_the_memory_tool_is_refused_with_its_text() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    let overflow = case
        .tool(
            Some("ene"),
            "memory",
            json!({
                "action": "update_premise",
                "text": "星の写真を撮るのが好きで、".repeat(200),
                "scope": "companion"
            }),
        )
        .await;
    assert!(overflow.is_error, "{}", overflow.text);
    assert!(overflow.text.contains("1500"), "{}", overflow.text);
    assert!(
        overflow.text.contains("呼び方は「ぺき」"),
        "the current memo is handed back to rewrite: {}",
        overflow.text
    );
    assert_eq!(
        case.host.kv("premise/companion/ene").expect("the memo")["text"],
        json!("呼び方は「ぺき」")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn update_premise_cannot_write_the_shared_memo_when_sharing_is_off() -> anyhow::Result<()> {
    let case = Case::with_settings(Map::from_iter([(
        "shared_policy".to_owned(),
        json!("none"),
    )]))
    .await?;

    let refused = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "update_premise", "text": "利用者は東京に住んでいる", "scope": "shared" }),
        )
        .await;
    assert!(refused.is_error, "{}", refused.text);
    assert!(
        case.host.kv("premise/shared").is_none(),
        "nothing is written to the shared memo"
    );

    // This companion's own memo is still its own to write.
    let own = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
        )
        .await;
    assert!(!own.is_error, "{}", own.text);
    assert!(case.host.kv("premise/companion/ene").is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_edit_that_loses_a_write_landing_under_it_answers_changed_elsewhere()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.action(
        "memory.update",
        json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺき」" }),
    )
    .await?;
    let host = case.host.clone();
    // A compaction settles the same memo between the read and the write.
    case.host.edit_before_compare_and_set(move || {
        host.put_kv(
            "premise/companion/ene",
            json!({
                "text": "呼び方は「ぺきさん」",
                "updated_at": "2026-01-05T00:00:00Z",
                "revision": 2
            }),
        );
        Box::pin(async {})
    });

    let error = case
        .action_error(
            "memory.update",
            json!({
                "id": "premise/companion/ene",
                "text": "呼び方は「ぺき様」",
                "base_revision": 1
            }),
        )
        .await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "the screen is told to read again instead of overwriting: {error:?}"
    );
    let stored = case.host.kv("premise/companion/ene").expect("the memo");
    assert_eq!(
        stored["text"],
        json!("呼び方は「ぺきさん」"),
        "the write that landed stands"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_memo_another_session_extends_keeps_both_additions() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let host = case.host.clone();
    // Another work session adds its own line between the read and the write.
    case.host.edit_before_compare_and_set(move || {
        host.put_kv(
            "context/repo",
            json!({ "text": "ビルドは just build", "updated_at": "2026-01-05T00:00:00Z" }),
        );
        Box::pin(async {})
    });
    let add = json!({ "action": "add", "scope": "repo", "text": "テストは just test" });

    let refused = case.tool(Some("ene"), "context_memory", add.clone()).await;
    assert!(refused.is_error, "the hands are told to read again");
    let again = case.tool(Some("ene"), "context_memory", add).await;

    assert!(!again.is_error, "{}", again.text);
    let stored = case.host.kv("context/repo").expect("the memo");
    assert_eq!(
        stored["text"],
        json!("ビルドは just build\nテストは just test")
    );
    Ok(())
}
