#![forbid(unsafe_code)]

//! Behaviour tests for what one turn's prompt is shown: the cached head, the
//! per-turn tail, the work session's isolation, and the emotion that decays.

#[path = "mock/host.rs"]
mod mock;

use ene_domain::id::MessageId;
use mock::Case;
use serde_json::{Value, json};

/// The head and tail of one contribution, as one string a test can search.
fn all(contribution: &ene_plugin_abi::hooks::PromptContribution) -> String {
    format!(
        "{}{}",
        contribution.static_prefix.clone().unwrap_or_default(),
        contribution.dynamic_tail.clone().unwrap_or_default()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_premise_edit_mid_conversation_keeps_the_cached_head_until_the_next_compaction()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    // The companion writes the premise memo while they talk.
    let written = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
        )
        .await;
    assert!(!written.is_error, "{}", written.text);

    let first = case.turn("ene", Some("やあ")).await;
    let head = first.static_prefix.clone().expect("a cached head");
    assert!(head.contains("呼び方は「ぺき」"), "{head}");
    assert!(
        first
            .dynamic_tail
            .clone()
            .unwrap_or_default()
            .contains("前提メモの訂正"),
        "the just-written memo rides in the tail as well"
    );

    // Mid-conversation the person corrects it.
    let corrected = case
        .tool(
            Some("ene"),
            "memory",
            json!({ "action": "update_premise", "text": "呼び方は「ぺきさん」", "scope": "companion" }),
        )
        .await;
    assert!(!corrected.is_error, "{}", corrected.text);

    let second = case.turn("ene", Some("そういえば")).await;
    assert_eq!(
        second.static_prefix.as_deref(),
        Some(head.as_str()),
        "the cached head must not be rewritten mid-conversation"
    );
    let tail = second.dynamic_tail.clone().unwrap_or_default();
    assert!(tail.contains("呼び方は「ぺきさん」"), "{tail}");
    assert!(
        !tail.contains("呼び方は「ぺき」"),
        "only the corrected memo is shown: {tail}"
    );

    // The next compaction rebuilds the head and drops the carried edit.
    case.host.queue_reply("{}");
    case.compact("ene", &MessageId::new_uuid()).await?;
    let third = case.turn("ene", Some("で、続きだけど")).await;
    let rebuilt = third.static_prefix.clone().unwrap_or_default();
    assert!(rebuilt.contains("呼び方は「ぺきさん」"), "{rebuilt}");
    assert!(!rebuilt.contains("呼び方は「ぺき」\n"), "{rebuilt}");
    assert!(
        !third
            .dynamic_tail
            .unwrap_or_default()
            .contains("前提メモの訂正"),
        "the head holds the correction now, so the tail need not repeat it"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_sees_only_the_environment_memo_and_the_skill_summaries()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    // What the head keeps.
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
    )
    .await;
    case.action(
        "mind.update",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "穏やか",
            "interest": "星",
            "base_revision": 0
        }),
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
    // What only the hands keep.
    case.tool(
        Some("ene"),
        "context_memory",
        json!({ "action": "add", "scope": "default", "text": "このリポジトリは just test で検証する" }),
    )
    .await;
    case.tool(
        Some("ene"),
        "skill_manage",
        json!({
            "action": "create",
            "name": "rust-fix",
            "description": "Rust の直し方",
            "body": "1. cargo check を流す"
        }),
    )
    .await;

    let head = all(&case.turn("ene", Some("星を見るのが好きなんだよね")).await);
    for personal in [
        "呼び方は「ぺき」",
        "星を見るのが好き",
        "相棒",
        "少し砕けた口調になる",
    ] {
        assert!(head.contains(personal), "the head sees {personal}: {head}");
    }
    assert!(
        !head.contains("just test") && !head.contains("rust-fix"),
        "the dialogue head is not shown the hands' knowledge: {head}"
    );

    let hands = case.work_turn("ene").await;
    assert_eq!(
        hands.static_prefix, None,
        "a work session gets no personal head at all"
    );
    let tail = hands.dynamic_tail.unwrap_or_default();
    assert!(tail.contains("just test"), "{tail}");
    assert!(tail.contains("rust-fix: Rust の直し方"), "{tail}");
    for personal in [
        "呼び方は「ぺき」",
        "星を見るのが好き",
        "相棒",
        "少し砕けた口調になる",
        "落ち着いている",
    ] {
        assert!(
            !tail.contains(personal),
            "the hands must not see {personal}: {tail}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_emotion_decays_after_six_hours_while_relationship_and_interest_stay()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.action(
        "mind.update",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "穏やか",
            "interest": "星",
            "base_revision": 0
        }),
    )
    .await?;
    let fresh = case
        .turn("ene", None)
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(fresh.contains("嬉しい"), "{fresh}");
    assert!(fresh.contains("いまの心"), "{fresh}");

    // Six hours later the emotion has decayed back to the companion's own calm.
    case.host.put_kv(
        "mind/ene",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "穏やか",
            "interest": "星",
            "revision": 1,
            "updated_at": "2020-01-01T00:00:00Z"
        }),
    );
    let stale = case
        .turn("ene", None)
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(!stale.contains("嬉しい"), "the emotion decayed: {stale}");
    assert!(stale.contains("落ち着いている"), "{stale}");
    for lasting in ["相棒", "穏やか", "星"] {
        assert!(
            stale.contains(lasting),
            "relationship, tendency and interest do not fade: {lasting}: {stale}"
        );
    }

    // `mind.get` reads the same settled view, and the record itself is untouched.
    let view = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(view["emotion"], json!("落ち着いている"));
    assert_eq!(view["relationship"], json!("相棒"));
    assert_eq!(view["revision"], json!(1));
    let stored = case.host.kv("mind/ene").expect("the mind is still stored");
    assert_eq!(
        stored["emotion"],
        json!("嬉しい"),
        "the view decays, the stored record does not"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mind_never_written_reads_as_empty_facets_at_revision_zero() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let view = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    let expected: Value = json!({
        "companion_id": "ene",
        "emotion": "",
        "relationship": "",
        "tendency": "",
        "interest": "",
        "revision": 0,
        "updated_at": ""
    });
    assert_eq!(view, expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_keeps_the_memorable_and_leaves_out_what_was_marked_forgotten() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 8 }),
    )
    .await;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのは好きだけど写真は消してほしい", "importance": 0 }),
    )
    .await;

    let tail = case
        .turn("ene", Some("星を見るのが好き"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(tail.contains("星を見るのが好き"), "{tail}");
    assert!(
        !tail.contains("星を見るのは好きだけど写真は消してほしい"),
        "importance 0 is out of recall: {tail}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_falls_back_to_the_text_index_when_no_embedding_model_answers() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.host.take_embedding_down();
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
    )
    .await;
    let tail = case
        .turn("ene", Some("星を見るのが好きなんだよね"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        tail.contains("星を見るのが好き"),
        "the full-text side still recalls: {tail}"
    );
    assert!(
        case.host.embedding_requests().len() >= 2,
        "the plugin asked, and carried on without an answer"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_memory_tool_acts_for_the_calling_companion_and_never_for_one_its_arguments_name()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    // The arguments try to speak for another companion; the call's own id wins.
    let stored = case
        .tool(
            Some("ene"),
            "memory",
            json!({
                "action": "remember",
                "text": "星を見るのが好き",
                "importance": 6,
                "companion_id": "someone-else"
            }),
        )
        .await;
    assert!(!stored.is_error, "{}", stored.text);
    let documents = case.host.docs();
    let document = documents.values().next().expect("one memory");
    assert_eq!(
        document.companion_id,
        Some(ene_domain::id::CompanionId::from("ene"))
    );

    // A call that names no companion can store nothing at all.
    let refused = case
        .tool(
            None,
            "memory",
            json!({ "action": "remember", "text": "別人の記憶", "importance": 6 }),
        )
        .await;
    assert!(refused.is_error, "{}", refused.text);
    assert_eq!(case.host.docs().len(), 1, "nothing else was stored");

    // And an unknown tool is answered, not guessed at.
    let unknown = case.tool(Some("ene"), "memory_forge", json!({})).await;
    assert!(unknown.is_error, "{}", unknown.text);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn both_premise_corrections_ride_the_tail_until_the_next_compaction() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // Both memos are written and read into the cached head.
    for (text, scope) in [
        ("利用者は東京に住んでいる", "shared"),
        ("呼び方は「ぺき」", "companion"),
    ] {
        let written = case
            .tool(
                Some("ene"),
                "memory",
                json!({ "action": "update_premise", "text": text, "scope": scope }),
            )
            .await;
        assert!(!written.is_error, "{}", written.text);
    }
    let head = case
        .turn("ene", None)
        .await
        .static_prefix
        .expect("a cached head");
    for memo in ["利用者は東京に住んでいる", "呼び方は「ぺき」"] {
        assert!(head.contains(memo), "{memo} is in the head: {head}");
    }

    // The person corrects the shared memo and then the companion memo.
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "利用者は大阪に住んでいる", "base_revision": 1 }),
    )
    .await?;
    case.action(
        "memory.update",
        json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺきさん」", "base_revision": 1 }),
    )
    .await?;

    let turn = case.turn("ene", Some("そういえば")).await;
    assert_eq!(
        turn.static_prefix.as_deref(),
        Some(head.as_str()),
        "the cached head must not be rewritten mid-conversation"
    );
    let tail = turn.dynamic_tail.clone().unwrap_or_default();
    assert!(
        tail.contains("利用者は大阪に住んでいる"),
        "the first correction is still carried: {tail}"
    );
    assert!(
        tail.contains("呼び方は「ぺきさん」"),
        "and so is the second: {tail}"
    );

    // The next compaction rebuilds the head with both and clears both slots.
    case.host.queue_reply("{}");
    case.compact("ene", &MessageId::new_uuid()).await?;
    let rebuilt = case.turn("ene", Some("で、続きだけど")).await;
    let head = rebuilt.static_prefix.unwrap_or_default();
    for corrected in ["利用者は大阪に住んでいる", "呼び方は「ぺきさん」"] {
        assert!(
            head.contains(corrected),
            "{corrected} is in the head: {head}"
        );
    }
    assert!(
        !rebuilt
            .dynamic_tail
            .unwrap_or_default()
            .contains("前提メモの訂正"),
        "the head holds both now, so the tail repeats neither"
    );
    Ok(())
}
