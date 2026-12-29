#![forbid(unsafe_code)]

//! Behaviour tests for the standard `memory.v1` and `skill.v1` actions the
//! settings screen drives, including the typed failures it acts on.

#[path = "mock/host.rs"]
mod mock;

use ene_plugin_abi::actions::ActionError;
use mock::{Case, memory_id};
use serde_json::{Value, json};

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
