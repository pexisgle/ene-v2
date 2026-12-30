#![forbid(unsafe_code)]

//! Behaviour tests for what one turn's prompt is shown: the cached head, the
//! per-turn tail, the work session's isolation and its own scopes, recall from a
//! stimulus, and the emotion that fades.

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
        !tail.contains("呼び方は「ぺき」\n"),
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

    let hands = case.work_turn("ene", &["default"]).await;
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
    ] {
        assert!(
            !tail.contains(personal),
            "the hands must not see {personal}: {tail}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_is_shown_only_the_memos_of_the_scopes_it_acts_on() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for (scope, text) in [
        ("C:/work/ene", "ene は just test で検証する"),
        ("C:/work/mio", "mio は cargo nextest を使う"),
        ("default", "既定の作業メモ"),
    ] {
        let written = case
            .tool(
                Some("ene"),
                "context_memory",
                json!({ "action": "add", "scope": scope, "text": text }),
            )
            .await;
        assert!(!written.is_error, "{}", written.text);
    }

    // The session acts on one workspace, written the way a Windows client writes
    // it; the memo is found under the one normal form.
    let tail = case
        .work_turn("ene", &["C:\\work\\ene\\"])
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(tail.contains("ene は just test で検証する"), "{tail}");
    assert!(
        !tail.contains("mio は cargo nextest を使う"),
        "another workspace's memo is not shown: {tail}"
    );
    assert!(
        !tail.contains("既定の作業メモ"),
        "a scope the session does not act on is not shown: {tail}"
    );

    // A session that names no scope is shown no memo at all.
    assert_eq!(
        case.work_turn("ene", &[]).await.dynamic_tail,
        None,
        "no scopes, no memos"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_bound_to_another_workspace_is_not_listed_for_this_session() -> anyhow::Result<()> {
    let case = Case::new().await?;
    for (name, context) in [("shared", None), ("ene-only", Some("C:/work/ene"))] {
        let mut request = json!({ "action": "create", "name": name, "body": "手順" });
        if let Some(context) = context {
            request["context"] = json!(context);
        }
        let created = case.tool(Some("ene"), "skill_manage", request).await;
        assert!(!created.is_error, "{}", created.text);
    }

    let tail = case
        .work_turn("ene", &["C:/work/mio"])
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        tail.contains("shared: "),
        "a global skill is listed: {tail}"
    );
    assert!(
        !tail.contains("ene-only"),
        "a skill learned elsewhere is not claimed here: {tail}"
    );

    // The settings screen still lists both, whatever context they belong to.
    let listed = case.action("skill.list", json!({})).await?;
    assert_eq!(listed["skills"].as_array().map(Vec::len), Some(2));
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

    // Six hours later the emotion is gone: nothing stands in for it.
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
    assert!(
        !stale.contains("感情"),
        "no emotion is invented in its place: {stale}"
    );
    for lasting in ["相棒", "穏やか", "星"] {
        assert!(
            stale.contains(lasting),
            "relationship, tendency and interest do not fade: {lasting}: {stale}"
        );
    }

    // `mind.get` reads the same settled view with the record's own stamp, and
    // the record itself is untouched.
    let view = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(view["emotion"], json!(""));
    assert_eq!(view["relationship"], json!("相棒"));
    assert_eq!(view["revision"], json!(1));
    assert_eq!(view["updated_at"], json!("2020-01-01T00:00:00Z"));
    let stored = case.host.kv("mind/ene").expect("the mind is still stored");
    assert_eq!(
        stored["emotion"],
        json!("嬉しい"),
        "the view decays, the stored record does not"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_of_another_facet_does_not_revive_a_faded_emotion() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.host.put_kv(
        "mind/ene",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "",
            "interest": "",
            "revision": 1,
            "updated_at": "2020-01-01T00:00:00Z"
        }),
    );

    // The page saves a new interest, leaving the emotion as it read: gone.
    let written = case
        .action(
            "mind.update",
            json!({ "companion_id": "ene", "interest": "星", "base_revision": 1 }),
        )
        .await?;
    assert_eq!(written["emotion"], json!(""));
    assert_eq!(written["interest"], json!("星"));

    let tail = case
        .turn("ene", None)
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        !tail.contains("嬉しい"),
        "another facet's update never revives the emotion: {tail}"
    );
    assert!(tail.contains("星"), "{tail}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_the_mind_page_unchanged_does_not_write_a_faded_emotion_back() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.host.put_kv(
        "mind/ene",
        json!({
            "companion_id": "ene",
            "emotion": "嬉しい",
            "relationship": "相棒",
            "tendency": "",
            "interest": "",
            "revision": 1,
            "updated_at": "2020-01-01T00:00:00Z"
        }),
    );
    // What the page read.
    let view = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(view["emotion"], json!(""));

    // What it saves back, unchanged.
    let saved = case
        .action(
            "mind.update",
            json!({
                "companion_id": "ene",
                "emotion": view["emotion"].clone(),
                "relationship": view["relationship"].clone(),
                "interest": view["interest"].clone(),
                "base_revision": 1
            }),
        )
        .await?;
    assert_eq!(
        saved["emotion"],
        json!(""),
        "the faded emotion is not written back"
    );
    let tail = case
        .turn("ene", None)
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(!tail.contains("嬉しい"), "{tail}");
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
async fn recall_uses_the_stimulus_when_the_person_said_nothing() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
    )
    .await;

    let tail = case
        .woken_turn("ene", "星を見るのが好きだよね")
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        tail.contains("星を見るのが好き"),
        "what woke the companion is the cue: {tail}"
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
async fn a_slow_query_embedding_falls_back_to_the_text_index() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
    )
    .await;
    // Now the embedding model stops answering at all: recall has 800 ms, then
    // goes on with the text side rather than holding the answer back.
    case.host.never_answer_embeddings();
    let tail = case
        .turn("ene", Some("星を見るのが好きなんだよね"))
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        tail.contains("星を見るのが好き"),
        "the text index answers instead: {tail}"
    );
    assert!(
        case.host.embedding_requests().len() >= 2,
        "the query embedding was asked for before falling back"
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

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_stored_before_supersedes_became_a_list_is_still_recalled() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
    )
    .await;
    let id = mock::memory_id(&case, "星を見るのが好き");

    for old in [Value::Null, json!("an-older-memory")] {
        case.host
            .patch_metadata(&id, &json!({ "supersedes": old.clone() }));
        let shown = all(&case.turn("ene", Some("星を見るのが好き")).await);
        assert!(shown.contains("星を見るのが好き"), "{old}: {shown}");
    }
    Ok(())
}
