#![forbid(unsafe_code)]

//! What one turn's prompt is shown: the cached head, the per-turn tail, the work
//! session's isolation, recall, and the emotion that fades.

#[path = "support/mod.rs"]
mod support;

use ene_domain::id::CompanionId;
use serde_json::json;
use support::{Case, head, memory_id, ok, only_memory, record, shown, tail};

#[tokio::test(flavor = "multi_thread")]
async fn premise_edits_ride_the_tail_while_the_cached_head_stays_byte_identical()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    case.premise("ene", "shared", "利用者は東京に住んでいる")
        .await;
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    let cached = head(&case.turn("ene", None).await);
    assert!(cached.contains("利用者は東京に住んでいる"), "{cached}");
    assert!(cached.contains("呼び方は「ぺき」"), "{cached}");

    // Mid-conversation the person corrects both memos from the settings screen.
    let shared =
        json!({ "id": "premise/shared", "text": "利用者は大阪に住んでいる", "base_revision": 1 });
    assert_eq!(
        case.action("memory.update", shared).await?["revision"],
        json!(2)
    );
    let own = json!({ "id": "premise/companion/ene", "text": "呼び方は「ぺきさん」", "base_revision": 1 });
    case.action("memory.update", own).await?;

    let turn = case.turn("ene", Some("そういえば")).await;
    assert_eq!(
        turn.static_prefix.as_deref(),
        Some(cached.as_str()),
        "the cached head must not be rewritten mid-conversation"
    );
    let carried = tail(&turn);
    assert!(carried.contains("利用者は大阪に住んでいる"), "{carried}");
    assert!(
        !carried.contains("利用者は東京に住んでいる"),
        "only the correction: {carried}"
    );

    // The next compaction rebuilds the head and drops the carried edits.
    case.host.queue_reply("{}");
    case.compact("ene").await?;
    let rebuilt = case.turn("ene", Some("で、続きだけど")).await;
    assert!(
        head(&rebuilt).contains("利用者は大阪に住んでいる"),
        "{}",
        head(&rebuilt)
    );
    assert!(
        !tail(&rebuilt).contains("前提メモの訂正"),
        "the head holds the corrections now, so the tail repeats none"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_sees_its_own_scopes_and_skills_only() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.premise("ene", "companion", "呼び方は「ぺき」").await;
    case.remember("ene", "星を見るのが好き", 7.0).await;
    let mind = json!({ "companion_id": "ene", "emotion": "嬉しい", "relationship": "相棒", "base_revision": 0 });
    case.action("mind.update", mind).await?;
    case.seed(
        "growth/ene",
        json!({ "items": [{ "id": "g1", "text": "少し砕けた口調になる", "updated_at": "" }], "revision": 1 }),
    );
    for (scope, text) in [
        ("C:/work/ene", "ene は just test で検証する"),
        ("C:/work/mio", "mio は cargo nextest を使う"),
    ] {
        let add = json!({ "action": "add", "scope": scope, "text": text });
        ok(&case.tool(Some("ene"), "context_memory", add).await);
    }
    let skill = json!({
        "action": "create",
        "name": "rust-fix",
        "description": "Rust の直し方",
        "context": "C:/work/ene",
        "body": "cargo check を流す"
    });
    ok(&case.tool(Some("ene"), "skill_manage", skill).await);

    // The head keeps everything personal, and none of the hands' knowledge.
    let seen = shown(&case.turn("ene", Some("星を見るのが好きなんだよね")).await);
    for personal in [
        "呼び方は「ぺき」",
        "星を見るのが好き",
        "相棒",
        "少し砕けた口調になる",
    ] {
        assert!(seen.contains(personal), "the head sees {personal}: {seen}");
    }
    assert!(
        !seen.contains("just test") && !seen.contains("rust-fix"),
        "{seen}"
    );

    // The session acts on a Windows-typed path: the memo and the skill are found
    // under the one normal form, and nothing personal comes with them.
    let hands = case.work_turn("ene", &["C:\\work\\ene\\"]).await;
    assert_eq!(
        hands.static_prefix, None,
        "a work session gets no personal head"
    );
    let seen = tail(&hands);
    assert!(seen.contains("ene は just test で検証する"), "{seen}");
    assert!(seen.contains("rust-fix: Rust の直し方"), "{seen}");
    assert!(
        !seen.contains("mio は cargo nextest"),
        "another workspace's memo: {seen}"
    );
    for personal in [
        "呼び方は「ぺき」",
        "星を見るのが好き",
        "相棒",
        "少し砕けた口調になる",
    ] {
        assert!(
            !seen.contains(personal),
            "the hands must not see {personal}: {seen}"
        );
    }
    assert_eq!(
        case.work_turn("ene", &[]).await.dynamic_tail,
        None,
        "no scopes, no memos"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_emotion_decays_after_six_hours_and_another_facets_edit_does_not_revive_it()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    let long_ago = "2020-01-01T00:00:00Z";
    case.seed_mind("ene", "嬉しい", "相棒", long_ago);

    // Six hours later the emotion is gone, and nothing stands in for it.
    let seen = tail(&case.turn("ene", None).await);
    assert!(!seen.contains("嬉しい"), "the emotion decayed: {seen}");
    assert!(
        !seen.contains("感情"),
        "no emotion is invented in its place: {seen}"
    );
    assert!(
        seen.contains("相棒"),
        "the relationship does not fade: {seen}"
    );

    // `mind.get` reads the same settled view, and the record itself is untouched.
    let view = case
        .action("mind.get", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(view["emotion"], json!(""));
    assert_eq!(view["revision"], json!(1));
    assert_eq!(record(&case, "mind/ene")["emotion"], json!("嬉しい"));

    // The page saves a new interest, leaving the emotion as it read: gone.
    let saved = json!({ "companion_id": "ene", "interest": "月", "base_revision": 1 });
    let written = case.action("mind.update", saved).await?;
    assert_eq!(written["emotion"], json!(""));
    assert!(!tail(&case.turn("ene", None).await).contains("嬉しい"));

    // A mind never written reads as empty facets at revision zero.
    let empty = case
        .action("mind.get", json!({ "companion_id": "mio" }))
        .await?;
    assert_eq!(empty["revision"], json!(0));
    assert_eq!(empty["emotion"], json!(""));
    assert_eq!(empty["relationship"], json!(""));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_keeps_the_memorable_and_leaves_out_what_was_marked_forgotten() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 8.0).await;
    case.remember("ene", "星を見るのは好きだけど写真は消してほしい", 0.0)
        .await;

    let seen = tail(&case.turn("ene", Some("星を見るのが好き")).await);
    assert!(seen.contains("星を見るのが好き"), "{seen}");
    assert!(
        !seen.contains("写真は消してほしい"),
        "importance 0 is out of recall: {seen}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_uses_the_stimulus_and_falls_back_to_the_text_index() -> anyhow::Result<()> {
    // What woke the companion is the cue, and a missing embedding model only
    // costs the vector side.
    for (silent, cue) in [
        (false, None),
        (true, None),
        (false, Some("星を見るのが好きだよね")),
    ] {
        let case = Case::new().await?;
        case.remember("ene", "星を見るのが好き", 6.0).await;
        if silent {
            case.host.silence_embeddings();
        } else {
            case.host.fail_embeddings();
        }
        let turn = match cue {
            Some(cue) => case.woken_turn("ene", cue).await,
            None => case.turn("ene", Some("星を見るのが好きなんだよね")).await,
        };
        let seen = tail(&turn);
        assert!(
            seen.contains("星を見るのが好き"),
            "silent={silent} cue={cue:?}: {seen}"
        );
        assert!(
            case.host.embedding_requests().len() >= 2,
            "the plugin asked, and carried on without an answer"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_memory_tool_acts_for_the_calling_companion_only() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // The arguments try to speak for another companion; the call's own id wins.
    let stored = json!({
        "action": "remember",
        "text": "星を見るのが好き",
        "importance": 6,
        "companion_id": "someone-else"
    });
    ok(&case.memory("ene", stored).await);
    assert_eq!(
        only_memory(&case).companion_id,
        Some(CompanionId::from("ene"))
    );

    // A call that names no companion can store nothing at all.
    let refused = json!({ "action": "remember", "text": "別人の記憶", "importance": 6 });
    assert!(case.tool(None, "memory", refused).await.is_error);
    assert_eq!(case.host.documents().len(), 1, "nothing else was stored");

    // And an unknown tool is answered, not guessed at.
    assert!(
        case.tool(Some("ene"), "memory_forge", json!({}))
            .await
            .is_error
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_stored_with_a_legacy_supersedes_field_is_still_recalled() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.remember("ene", "星を見るのが好き", 7.0).await;
    let id = memory_id(&case, "星を見るのが好き");

    // Older versions stored a single id, or a null, where metadata now carries
    // nothing: a memory whose bookkeeping holds one must still be recalled.
    for legacy in [json!(null), json!("an-older-memory")] {
        case.patch_metadata(&id, &json!({ "supersedes": legacy }));
        let seen = shown(&case.turn("ene", Some("星を見るのが好き")).await);
        assert!(seen.contains("星を見るのが好き"), "{seen}");
    }
    Ok(())
}
