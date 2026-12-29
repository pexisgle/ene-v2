#![forbid(unsafe_code)]

//! Behaviour tests for the `SKILL.md` documents: the two directories, the
//! merge, and what a history erase and a companion deletion leave standing.

#[path = "mock/host.rs"]
mod mock;

use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::hooks::EraseScope;
use mock::{Case, memory_id, skill_files};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn a_learned_skill_and_a_saved_skill_live_in_different_directories() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let learned = case
        .tool(
            Some("ene"),
            "skill_manage",
            json!({
                "action": "create",
                "name": "rust-fix",
                "description": "Rust の直し方",
                "body": "1. cargo check を流す\n2. 失敗した場所だけ直す"
            }),
        )
        .await;
    assert!(!learned.is_error, "{}", learned.text);
    let saved = case
        .action(
            "skill.save",
            json!({
                "name": "release",
                "description": "配布の手順",
                "body": "1. just verify\n2. just test"
            }),
        )
        .await?;
    assert_eq!(saved["name"], json!("release"));

    assert_eq!(
        skill_files(&case),
        vec![
            "settings/skills/release/SKILL.md".to_owned(),
            "skills/rust-fix/SKILL.md".to_owned(),
        ]
    );

    let listed = case.action("skill.list", json!({})).await?;
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    assert_eq!(names, vec!["release", "rust-fix"]);

    // The hands see one line per skill, and the body only when they read it.
    let tail = case.work_turn("ene").await.dynamic_tail.unwrap_or_default();
    assert!(tail.contains("rust-fix: Rust の直し方"), "{tail}");
    assert!(tail.contains("release: 配布の手順"), "{tail}");
    assert!(!tail.contains("cargo check を流す"), "{tail}");

    let body = case
        .tool(
            Some("ene"),
            "skill_manage",
            json!({ "action": "read", "name": "rust-fix" }),
        )
        .await;
    assert!(body.text.contains("cargo check を流す"), "{}", body.text);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_saved_skill_wins_a_name_collision() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "skill_manage",
        json!({
            "action": "create",
            "name": "deploy",
            "description": "学習した配布手順",
            "body": "古い手順"
        }),
    )
    .await;
    case.action(
        "skill.save",
        json!({ "name": "deploy", "description": "自分の配布手順", "body": "新しい手順" }),
    )
    .await?;

    let listed = case.action("skill.list", json!({})).await?;
    let skills = listed["skills"].as_array().expect("skills");
    assert_eq!(skills.len(), 1, "one name is one document");
    assert_eq!(skills[0]["description"], json!("自分の配布手順"));

    let read = case
        .action("skill.get", json!({ "name": "deploy" }))
        .await?;
    assert_eq!(read["body"], json!("新しい手順"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_cannot_name_a_path_and_a_missing_one_is_not_found() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let error = case
        .action_error("skill.get", json!({ "name": "../../etc/passwd" }))
        .await;
    assert!(
        matches!(error, ActionError::InvalidInput { .. }),
        "{error:?}"
    );

    let error = case
        .action_error("skill.get", json!({ "name": "not-there" }))
        .await;
    assert!(matches!(error, ActionError::NotFound(_)), "{error:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_delete_removes_the_document_from_both_directories() -> anyhow::Result<()> {
    let case = Case::new().await?;
    case.tool(
        Some("ene"),
        "skill_manage",
        json!({ "action": "create", "name": "rust-fix", "description": "直し方", "body": "手順" }),
    )
    .await;
    case.action(
        "skill.save",
        json!({ "name": "release", "description": "配布", "body": "手順" }),
    )
    .await?;

    case.action("skill.delete", json!({ "name": "rust-fix" }))
        .await?;
    case.action("skill.delete", json!({ "name": "release" }))
        .await?;
    assert_eq!(skill_files(&case), Vec::<String>::new());
    // Deleting nothing is still a success: the screen can retry safely.
    case.action("skill.delete", json!({ "name": "release" }))
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_companion_erase_takes_its_own_records_and_leaves_shared_facts_and_skills()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    seed(&case).await?;

    case.erase(EraseScope::Conversation, Some("ene")).await;

    for key in [
        "mind/ene",
        "premise/companion/ene",
        "growth/ene",
        "compact/ene",
    ] {
        assert!(case.host.kv(key).is_none(), "{key} is erased");
    }
    assert!(
        case.host.kv("premise/shared").is_some(),
        "the shared premise memo stays"
    );
    assert!(
        case.host
            .docs()
            .values()
            .all(|document| document.companion_id.is_none()),
        "only the shared memories stay"
    );
    assert_eq!(
        skill_files(&case),
        vec![
            "settings/skills/release/SKILL.md".to_owned(),
            "skills/rust-fix/SKILL.md".to_owned(),
        ],
        "a single companion's erase leaves the skills alone"
    );
    // The prompt forgets the erased companion at once, and keeps the shared memo.
    let head = case.turn("ene", None).await;
    let personal = head.static_prefix.clone().unwrap_or_default();
    for gone in ["呼び方は「ぺき」", "少し砕けた口調"] {
        assert!(!personal.contains(gone), "{gone} is gone: {personal}");
    }
    assert!(personal.contains("利用者は東京に住んでいる"), "{personal}");
    assert_eq!(
        head.dynamic_tail, None,
        "the mind and the memories are gone"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_companion_keeps_the_shared_memories_and_the_saved_skills() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    seed(&case).await?;

    case.delete_companion("ene").await;

    let documents = case.host.docs();
    assert!(
        documents
            .values()
            .all(|document| document.companion_id.is_none()),
        "the shared memories stay, the companion's own go"
    );
    assert!(case.host.kv("premise/shared").is_some());
    assert!(case.host.kv("mind/ene").is_none());
    assert_eq!(
        skill_files(&case),
        vec![
            "settings/skills/release/SKILL.md".to_owned(),
            "skills/rust-fix/SKILL.md".to_owned(),
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_history_erase_takes_the_conversation_skills_and_the_person_saved_ones_stay()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    seed(&case).await?;

    case.erase(EraseScope::Conversation, None).await;

    assert_eq!(
        case.host.kv_keys(),
        Vec::<String>::new(),
        "no record is left"
    );
    assert!(case.host.docs().is_empty(), "no memory is left");
    assert_eq!(
        skill_files(&case),
        vec!["settings/skills/release/SKILL.md".to_owned()],
        "the person's own skill survives a history erase"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_data_reset_takes_every_skill_as_well() -> anyhow::Result<()> {
    let case = Case::new().await?;
    seed(&case).await?;

    case.erase(EraseScope::All, None).await;

    assert_eq!(case.host.kv_keys(), Vec::<String>::new());
    assert!(case.host.docs().is_empty());
    assert_eq!(
        skill_files(&case),
        Vec::<String>::new(),
        "a data reset removes the skills people saved too"
    );
    Ok(())
}

/// Puts one of everything into the plugin, for the erase tests.
async fn seed(case: &Case) -> anyhow::Result<()> {
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "星を見るのが好き", "importance": 7 }),
    )
    .await;
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "remember", "text": "近所にパン屋ができた", "scope": "shared", "importance": 5 }),
    )
    .await;
    assert_eq!(
        case.host
            .docs()
            .values()
            .filter(|document| document.companion_id.is_none())
            .count(),
        1,
        "one memory is shared"
    );
    assert_ne!(memory_id(case, "星を見るのが好き"), "");
    case.tool(
        Some("ene"),
        "memory",
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" }),
    )
    .await;
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "利用者は東京に住んでいる" }),
    )
    .await?;
    case.action(
        "mind.update",
        json!({ "companion_id": "ene", "emotion": "嬉しい", "base_revision": 0 }),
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
    case.tool(
        Some("ene"),
        "context_memory",
        json!({ "action": "add", "scope": "default", "text": "このリポジトリは just test で検証する" }),
    )
    .await;
    case.tool(
        Some("ene"),
        "skill_manage",
        json!({ "action": "create", "name": "rust-fix", "description": "直し方", "body": "手順" }),
    )
    .await;
    case.action(
        "skill.save",
        json!({ "name": "release", "description": "配布", "body": "手順" }),
    )
    .await?;
    Ok(())
}
