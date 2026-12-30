#![forbid(unsafe_code)]

//! The standard `memory.v1` and `skill.v1` actions the settings screen drives,
//! with the typed failures it acts on, and the tools the companion calls.

#[path = "support/mod.rs"]
mod support;

use ene_plugin_abi::actions::ActionError;
use serde_json::json;
use support::{Case, array, document, failed, memory_id, metadata, ok, record, tail, text};

#[tokio::test(flavor = "multi_thread")]
async fn memory_list_pages_every_kind_it_was_asked_for() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for index in 1..=3 {
        case.remember("ene", &format!("思い出{index}"), 5.0).await;
    }
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "東京に住んでいる" }),
    )
    .await?;
    case.seed(
        "growth/ene",
        json!({
            "items": [
                { "id": "g1", "text": "少し砕けた口調になる", "updated_at": "2026-01-02T00:00:00Z" },
                { "id": "g2", "text": "報告を短くまとめる", "updated_at": "2026-01-03T00:00:00Z" }
            ],
            "revision": 1
        }),
    );

    // Six items over pages of two: the cursor carries on where it stopped.
    let first = case.action("memory.list", json!({ "limit": 2 })).await?;
    assert_eq!(array(&first, "items").len(), 2);
    let cursor = text(&first, "next_cursor");
    let second = case
        .action("memory.list", json!({ "limit": 2, "cursor": cursor }))
        .await?;
    assert_eq!(array(&second, "items").len(), 2);
    assert_ne!(second["items"][0]["id"], first["items"][0]["id"]);

    let premise = case
        .action("memory.list", json!({ "kind": "premise_shared" }))
        .await?;
    let items = array(&premise, "items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!("premise/shared"));
    assert_eq!(items[0]["kind"], json!("premise_shared"));
    assert_eq!(items[0]["text"], json!("東京に住んでいる"));

    // Every tendency is one row, newest first, and the query filters it.
    let growth = case
        .action("memory.list", json!({ "kind": "growth" }))
        .await?;
    let items = array(&growth, "items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], json!("growth/ene/g2"));
    assert_eq!(items[0]["companion_id"], json!("ene"));
    let searched = case
        .action("memory.list", json!({ "kind": "growth", "query": "口調" }))
        .await?;
    assert_eq!(array(&searched, "items").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_list_reads_every_memory_past_the_first_page() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for index in 0..250 {
        case.seed_memory(
            &format!("memory-{index:03}"),
            Some("ene"),
            &format!("思い出{index}"),
        );
    }

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = case
            .action(
                "memory.list",
                json!({ "kind": "episodic", "limit": 100, "cursor": cursor }),
            )
            .await?;
        for item in array(&page, "items") {
            seen.push(text(&item, "id"));
        }
        if !page["next_cursor"].is_string() {
            break;
        }
        cursor = Some(text(&page, "next_cursor"));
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
async fn memory_update_moves_one_memory_and_names_what_broke() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 5.0).await;
    let id = memory_id(&case, "星を見るのが好き");

    let rewritten = json!({ "id": id, "text": "星を見るのが好きで、写真も撮る", "importance": 8, "base_revision": 0 });
    let updated = case.action("memory.update", rewritten).await?;
    assert_eq!(updated["text"], json!("星を見るのが好きで、写真も撮る"));
    assert_eq!(updated["importance"], json!(8.0));
    assert_eq!(updated["revision"], json!(1));
    assert_eq!(updated["kind"], json!("episodic"));

    // A stale revision is the conflict the screen retries from.
    let stale = json!({ "id": id, "text": "別の話", "base_revision": 0 });
    let error = case.action_error("memory.update", stale).await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );
    assert_eq!(document(&case, &id).text, "星を見るのが好きで、写真も撮る");

    // A value no memory may hold names its field, and a gone item is not found.
    let error = case
        .action_error("memory.update", json!({ "id": id, "importance": 12 }))
        .await;
    assert!(
        matches!(error, ActionError::InvalidInput { field: Some(ref field), .. } if field == "importance"),
        "{error:?}"
    );
    let gone = json!({ "id": "no-such-memory", "text": "幻" });
    assert!(matches!(
        case.action_error("memory.update", gone).await,
        ActionError::NotFound(_)
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_premise_memo_keeps_the_cached_head_and_checks_the_revision() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    let write = json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺき」" });
    case.action("memory.update", write).await?;
    let cached = support::head(&case.turn("ene", None).await);

    let corrected = json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺきさん」", "base_revision": 1 });
    let updated = case.action("memory.update", corrected).await?;
    assert_eq!(updated["revision"], json!(2));
    assert_eq!(updated["kind"], json!("premise_companion"));

    let turn = case.turn("ene", None).await;
    assert_eq!(
        turn.static_prefix.as_deref(),
        Some(cached.as_str()),
        "an edited premise never rewrites the cached head mid-conversation"
    );
    assert!(tail(&turn).contains("呼び方は「ぺきさん」"));

    let stale = json!({ "id": "premise/companion/ene", "text": "別の呼び方", "base_revision": 1 });
    let error = case.action_error("memory.update", stale).await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_delete_takes_a_memory_a_premise_and_a_tendency_idempotently() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 5.0).await;
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "東京に住んでいる" }),
    )
    .await?;
    case.seed(
        "growth/ene",
        json!({ "items": [{ "id": "g1", "text": "砕けた口調になる", "updated_at": "" }], "revision": 1 }),
    );

    for target in [
        memory_id(&case, "星を見るのが好き"),
        "premise/shared".to_owned(),
        "growth/ene/g1".to_owned(),
    ] {
        for _ in 0..2 {
            // A target already gone is what the screen wanted, not an error.
            assert_eq!(
                case.action("memory.delete", json!({ "id": target }))
                    .await?,
                serde_json::Value::Null
            );
        }
    }
    assert!(case.host.documents().is_empty(), "the memory is gone");
    assert!(
        case.host.get("premise/shared").is_none(),
        "the memo is gone"
    );
    assert_eq!(array(&record(&case, "growth/ene"), "items").len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mind_update_is_an_optimistic_lock_and_an_empty_facet_clears_it() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let first = json!({ "companion_id": "ene", "emotion": "嬉しい", "relationship": "相棒", "base_revision": 0 });
    let written = case.action("mind.update", first).await?;
    assert_eq!(written["revision"], json!(1));
    assert_eq!(written["emotion"], json!("嬉しい"));

    let stale = json!({ "companion_id": "ene", "emotion": "静か", "base_revision": 0 });
    let error = case.action_error("mind.update", stale).await;
    assert!(
        matches!(error, ActionError::ChangedElsewhere(_)),
        "{error:?}"
    );

    // An absent facet stays, an empty one clears it.
    let kept = json!({ "companion_id": "ene", "relationship": "親友", "base_revision": 1 });
    let kept = case.action("mind.update", kept).await?;
    assert_eq!(kept["emotion"], json!("嬉しい"), "absent facets stay");
    assert_eq!(kept["relationship"], json!("親友"));
    let cleared = json!({ "companion_id": "ene", "interest": "", "base_revision": 2 });
    let cleared = case.action("mind.update", cleared).await?;
    assert_eq!(cleared["interest"], json!(""), "an empty facet clears it");
    assert_eq!(cleared["revision"], json!(3));

    let seen = tail(&case.turn("ene", None).await);
    assert!(!seen.contains("関心"), "the cleared facet is gone: {seen}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_action_is_not_found_and_a_broken_request_names_no_field() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    assert!(matches!(
        case.action_error("memory.explode", json!({})).await,
        ActionError::NotFound(_)
    ));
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
    case.remember("ene", "星を見るのが好き", 5.0).await;
    let id = memory_id(&case, "星を見るのが好き");

    let refused = json!({ "action": "set_importance", "memory_id": id, "importance": 0 });
    failed(&case.memory("mio", refused).await);
    assert_eq!(
        metadata(&case, &id)["importance"],
        json!(5.0),
        "the owner keeps its weight"
    );

    let weighed = json!({ "action": "set_importance", "memory_id": id, "importance": 9 });
    ok(&case.memory("ene", weighed).await);
    assert_eq!(metadata(&case, &id)["importance"], json!(9.0));

    // A shared memory is every companion's to weigh.
    let shared = json!({ "action": "remember", "text": "近所にパン屋ができた", "scope": "shared", "importance": 4 });
    ok(&case.memory("ene", shared).await);
    let shared = memory_id(&case, "近所にパン屋ができた");
    ok(&case
        .memory(
            "mio",
            json!({ "action": "set_importance", "memory_id": shared, "importance": 6 }),
        )
        .await);
    assert_eq!(metadata(&case, &shared)["importance"], json!(6.0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_memorys_text_moves_or_clears_its_embedding() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 5.0).await;
    let id = memory_id(&case, "星を見るのが好き");
    let vector = document(&case, &id).embedding;
    assert!(vector.is_some(), "the memory was embedded");

    // A rewritten text gets a vector of the new words, not the old one.
    let rewritten =
        json!({ "id": id, "text": "星を見るのが好きで、写真も撮る", "base_revision": 0 });
    case.action("memory.update", rewritten).await?;
    let moved = document(&case, &id).embedding;
    assert_ne!(moved, vector);
    assert_eq!(
        moved,
        Some(vec![
            "星を見るのが好きで、写真も撮る".chars().count() as f32,
            1.0
        ])
    );

    // With no embedding model answering, the stale vector is cleared so the
    // full-text side ranks the memory instead.
    case.host.fail_embeddings();
    let again = json!({ "id": id, "text": "星の写真を撮るのが好き", "base_revision": 1 });
    case.action("memory.update", again).await?;
    let cleared = document(&case, &id);
    assert_eq!(cleared.text, "星の写真を撮るのが好き");
    assert_eq!(cleared.embedding, None, "no stale vector is left behind");

    // An edit that leaves the text alone keeps whatever the memory has.
    let weighed = json!({ "id": id, "importance": 7.0, "base_revision": 2 });
    assert_eq!(
        case.action("memory.update", weighed).await?["importance"],
        json!(7.0)
    );
    assert_eq!(document(&case, &id).embedding, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_that_does_not_fit_is_refused_with_its_limit_instead_of_cut() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    let too_long = "星の写真を撮るのが好きで、".repeat(200);

    // The settings screen gets a typed refusal naming the field and the limit.
    let edit = json!({ "id": "premise/companion/ene", "text": too_long, "base_revision": 1 });
    match case.action_error("memory.update", edit).await {
        ActionError::InvalidInput { field, message } => {
            assert_eq!(field.as_deref(), Some("text"));
            assert!(message.contains("1500"), "{message}");
        }
        other => panic!("expected an input error, got {other:?}"),
    }

    // The companion gets the whole current memo back, to rewrite in one call.
    let overflow = failed(
        &case
            .memory(
                "ene",
                json!({ "action": "update_premise", "text": too_long }),
            )
            .await,
    );
    assert!(overflow.contains("1500"), "{overflow}");
    assert!(overflow.contains("呼び方は「ぺき」"), "{overflow}");
    assert_eq!(
        record(&case, "premise/companion/ene")["text"],
        json!("呼び方は「ぺき」")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_addition_that_would_overflow_a_context_memo_answers_its_text_and_limit()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    let first = "このリポジトリは just test で検証する。".repeat(75);
    let add = json!({ "action": "add", "scope": "C:/work/ene", "text": first });
    ok(&case.tool(Some("ene"), "context_memory", add).await);

    let more = json!({ "action": "add", "scope": "C:/work/ene", "text": "あ".repeat(600) });
    let overflow = failed(&case.tool(Some("ene"), "context_memory", more).await);
    assert!(
        overflow.contains("2000"),
        "the answer names the limit: {overflow}"
    );
    assert!(
        overflow.contains(&first),
        "and holds the current text: {overflow}"
    );
    assert!(
        overflow.contains("replace"),
        "and says how to replace it: {overflow}"
    );

    // The whole text can then be replaced in one call.
    let stored = record(&case, "context/C:/work/ene");
    let replaced = json!({
        "action": "replace",
        "scope": "C:/work/ene",
        "old_text": text(&stored, "text"),
        "new_text": "このリポジトリは just test で検証する"
    });
    ok(&case.tool(Some("ene"), "context_memory", replaced).await);
    let stored = record(&case, "context/C:/work/ene");
    assert_eq!(
        stored["text"],
        json!("このリポジトリは just test で検証する")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn update_premise_cannot_write_the_shared_memo_when_sharing_is_off() -> anyhow::Result<()> {
    let case = Case::with(json!({ "shared_policy": "none" })).await?;
    let shared =
        json!({ "action": "update_premise", "text": "東京に住んでいる", "scope": "shared" });
    failed(&case.memory("ene", shared).await);
    assert!(
        case.host.get("premise/shared").is_none(),
        "nothing is written"
    );

    // This companion's own memo is still its own to write.
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    assert!(case.host.get("premise/companion/ene").is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_memo_another_session_extends_keeps_both_additions() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let host = case.host.clone();
    // Another work session adds its own line between the read and the write.
    case.host.before_compare_and_set(move || {
        host.seed("context/repo", json!({ "text": "ビルドは just build" }));
        Box::pin(async {})
    });
    let add = json!({ "action": "add", "scope": "repo", "text": "テストは just test" });

    failed(&case.tool(Some("ene"), "context_memory", add.clone()).await);
    ok(&case.tool(Some("ene"), "context_memory", add).await);
    assert_eq!(
        record(&case, "context/repo")["text"],
        json!("ビルドは just build\nテストは just test")
    );
    Ok(())
}
