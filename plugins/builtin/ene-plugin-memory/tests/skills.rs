#![forbid(unsafe_code)]

//! The `SKILL.md` documents: the two directories, the merge, who may write
//! which, and what a history erase and a companion deletion leave standing.

#[path = "support/mod.rs"]
mod support;

use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::hooks::EraseScope;
use serde_json::json;
use support::{Case, failed, memory_id, ok, skill_files};

#[tokio::test(flavor = "multi_thread")]
async fn a_learned_skill_and_a_saved_skill_live_in_different_directories() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let learned = json!({
        "action": "create",
        "name": "rust-fix",
        "description": "Rust の直し方",
        "body": "1. cargo check を流す\n2. 失敗した場所だけ直す"
    });
    ok(&case.tool(Some("ene"), "skill_manage", learned).await);
    let saved = json!({ "name": "release", "description": "配布の手順", "body": "1. just verify" });
    assert_eq!(
        case.action("skill.save", saved).await?["name"],
        json!("release")
    );
    let bound =
        json!({ "action": "create", "name": "ene-only", "body": "手順", "context": "C:/work/ene" });
    ok(&case.tool(Some("ene"), "skill_manage", bound).await);

    assert_eq!(
        skill_files(&case),
        vec![
            "settings/skills/release/SKILL.md".to_owned(),
            "skills/ene-only/SKILL.md".to_owned(),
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
    assert_eq!(names, vec!["ene-only", "release", "rust-fix"]);

    // The hands see one line per skill that applies to the scope they act on,
    // and the body only when they read it.
    let tail = case
        .work_turn("ene", &["C:/work/ene"])
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(tail.contains("rust-fix: Rust の直し方"), "{tail}");
    assert!(tail.contains("release: 配布の手順"), "{tail}");
    assert!(!tail.contains("cargo check を流す"), "{tail}");
    let elsewhere = case
        .work_turn("ene", &["C:/work/mio"])
        .await
        .dynamic_tail
        .unwrap_or_default();
    assert!(
        !elsewhere.contains("ene-only"),
        "a skill learned elsewhere is not claimed here"
    );

    let read = json!({ "action": "read", "name": "rust-fix" });
    let body = ok(&case.tool(Some("ene"), "skill_manage", read).await);
    assert!(body.contains("cargo check を流す"), "{body}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_saved_skill_wins_a_name_collision() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let learned = json!({ "action": "create", "name": "deploy", "description": "学習した手順", "body": "古い手順" });
    ok(&case.tool(Some("ene"), "skill_manage", learned).await);
    case.action(
        "skill.save",
        json!({ "name": "deploy", "description": "自分の手順", "body": "新しい手順" }),
    )
    .await?;

    let listed = case.action("skill.list", json!({})).await?;
    let skills = listed["skills"].as_array().expect("skills");
    assert_eq!(skills.len(), 1, "one name is one document");
    assert_eq!(skills[0]["description"], json!("自分の手順"));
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
    let learned =
        json!({ "action": "create", "name": "rust-fix", "description": "直し方", "body": "手順" });
    ok(&case.tool(Some("ene"), "skill_manage", learned).await);
    case.action(
        "skill.save",
        json!({ "name": "release", "description": "配布", "body": "手順" }),
    )
    .await?;

    for name in ["rust-fix", "release"] {
        case.action("skill.delete", json!({ "name": name })).await?;
    }
    assert_eq!(skill_files(&case), Vec::<String>::new());
    // Deleting nothing is still a success: the screen can retry safely.
    case.action("skill.delete", json!({ "name": "release" }))
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_manage_cannot_create_patch_or_delete_a_skill_the_person_saved() -> anyhow::Result<()>
{
    let case = Case::new().await?;
    let saved = json!({ "name": "release", "description": "配布の手順", "body": "1. just verify" });
    case.action("skill.save", saved).await?;

    // Creating the same name would only shadow the person's own document.
    let create = json!({ "action": "create", "name": "release", "description": "乗っ取り", "body": "別の手順" });
    failed(&case.tool(Some("ene"), "skill_manage", create).await);

    // Patching looks in the companion's own directory only, and says where to go.
    let patch = json!({ "action": "patch", "name": "release", "old_text": "just verify", "new_text": "just build" });
    let refused = failed(&case.tool(Some("ene"), "skill_manage", patch).await);
    assert!(refused.contains("設定画面"), "{refused}");

    // And deleting never reaches into `settings/skills/`.
    failed(
        &case
            .tool(
                Some("ene"),
                "skill_manage",
                json!({ "action": "delete", "name": "release" }),
            )
            .await,
    );

    assert_eq!(
        skill_files(&case),
        vec!["settings/skills/release/SKILL.md".to_owned()],
        "no shadow copy was written"
    );
    let kept = case
        .action("skill.get", json!({ "name": "release" }))
        .await?;
    assert_eq!(kept["body"], json!("1. just verify"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_manage_still_patches_and_deletes_the_skills_it_learned() -> anyhow::Result<()> {
    let case = Case::new().await?;
    let create = json!({ "action": "create", "name": "rust-fix", "description": "直し方", "body": "1. cargo check" });
    ok(&case.tool(Some("ene"), "skill_manage", create).await);

    let patch = json!({ "action": "patch", "name": "rust-fix", "old_text": "cargo check", "new_text": "cargo clippy" });
    ok(&case.tool(Some("ene"), "skill_manage", patch).await);
    let read = json!({ "action": "read", "name": "rust-fix" });
    assert!(ok(&case.tool(Some("ene"), "skill_manage", read).await).contains("cargo clippy"));

    ok(&case
        .tool(
            Some("ene"),
            "skill_manage",
            json!({ "action": "delete", "name": "rust-fix" }),
        )
        .await);
    assert_eq!(skill_files(&case), Vec::<String>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_with_neither_description_nor_context_round_trips_without_fences()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    let create = json!({ "action": "create", "name": "bare", "body": "1. まず数える" });
    ok(&case.tool(Some("ene"), "skill_manage", create).await);
    assert_eq!(
        raw_skill(&case, "skills/bare/SKILL.md"),
        "1. まず数える\n",
        "a skill with no frontmatter fields is written as its body"
    );

    // Patching it twice must never accumulate a fence.
    for (old_text, new_text) in [
        ("まず数える", "まず数え直す"),
        ("まず数え直す", "もう一度数える"),
    ] {
        let patch = json!({ "action": "patch", "name": "bare", "old_text": old_text, "new_text": new_text });
        ok(&case.tool(Some("ene"), "skill_manage", patch).await);
    }
    let raw = raw_skill(&case, "skills/bare/SKILL.md");
    assert_eq!(raw, "1. もう一度数える\n", "the body stays clean: {raw:?}");

    // A document somebody wrote with an empty fenced header reads cleanly too,
    // and the next patch drops the empty fences for good.
    let fenced = case.dir().join("skills").join("fenced");
    std::fs::create_dir_all(&fenced)?;
    std::fs::write(fenced.join("SKILL.md"), "---\r\n---\r\n\r\n手順だけ\r\n")?;
    let read = case
        .action("skill.get", json!({ "name": "fenced" }))
        .await?;
    assert_eq!(read["body"], json!("手順だけ"));
    assert_eq!(read["description"], json!(null));
    let patch = json!({ "action": "patch", "name": "fenced", "old_text": "手順だけ", "new_text": "手順を足す" });
    ok(&case.tool(Some("ene"), "skill_manage", patch).await);
    assert_eq!(raw_skill(&case, "skills/fenced/SKILL.md"), "手順を足す\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_companion_erase_takes_its_own_records_and_leaves_shared_facts_and_skills()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    seed_all(&case).await?;

    case.erase(EraseScope::Conversation, Some("ene")).await;

    for key in [
        "mind/ene",
        "premise/companion/ene",
        "growth/ene",
        "reflection/ene",
    ] {
        assert!(case.host.get(key).is_none(), "{key} is erased");
    }
    assert!(
        case.host.get("premise/shared").is_some(),
        "the shared premise memo stays"
    );
    assert!(
        case.host
            .documents()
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
    seed_all(&case).await?;

    case.delete_companion("ene").await;

    assert!(
        case.host
            .documents()
            .values()
            .all(|document| document.companion_id.is_none()),
        "the shared memories stay, the companion's own go"
    );
    assert!(case.host.get("premise/shared").is_some());
    assert!(case.host.get("mind/ene").is_none());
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
async fn a_full_history_erase_takes_the_conversation_skills_and_the_saved_ones_stay()
-> anyhow::Result<()> {
    let case = Case::new().await?;
    seed_all(&case).await?;

    case.erase(EraseScope::Conversation, None).await;

    assert_eq!(case.host.keys(), Vec::<String>::new(), "no record is left");
    assert!(case.host.documents().is_empty(), "no memory is left");
    assert_eq!(
        skill_files(&case),
        vec!["settings/skills/release/SKILL.md".to_owned()],
        "the person's own skill survives a history erase"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_data_reset_takes_every_skill_and_every_cached_head() -> anyhow::Result<()> {
    let case = Case::new().await?;
    // Two companions, each with a premise memo it has already read into its head.
    for companion in ["ene", "mio"] {
        let call = json!({ "action": "update_premise", "text": format!("{companion} の呼び方"), "scope": "companion" });
        ok(&case.tool(Some(companion), "memory", call).await);
        case.turn(companion, None).await;
    }
    seed_all(&case).await?;

    // The reset names one companion, but it wipes every record of the plugin.
    case.erase(EraseScope::All, Some("ene")).await;

    assert_eq!(case.host.keys(), Vec::<String>::new());
    assert!(case.host.documents().is_empty());
    assert_eq!(
        skill_files(&case),
        Vec::<String>::new(),
        "a data reset removes every skill"
    );
    assert_eq!(
        case.turn("mio", None).await.static_prefix,
        None,
        "the other companion's cached head must not outlive the reset"
    );
    Ok(())
}

/// Puts one of everything into the plugin, for the erase tests.
async fn seed_all(case: &Case) -> anyhow::Result<()> {
    case.remember("ene", "星を見るのが好き", 7.0).await;
    let shared = json!({ "action": "remember", "text": "近所にパン屋ができた", "scope": "shared", "importance": 5 });
    ok(&case.tool(Some("ene"), "memory", shared).await);
    let premise =
        json!({ "action": "update_premise", "text": "呼び方は「ぺき」", "scope": "companion" });
    ok(&case.tool(Some("ene"), "memory", premise).await);
    case.action(
        "memory.update",
        json!({ "id": "premise/shared", "text": "利用者は東京に住んでいる" }),
    )
    .await?;
    let mind = json!({ "companion_id": "ene", "emotion": "嬉しい", "base_revision": 0 });
    case.action("mind.update", mind).await?;
    case.seed(
        "growth/ene",
        json!({ "items": [{ "id": "g1", "text": "少し砕けた口調になる", "updated_at": "" }], "revision": 1 }),
    );
    let memo = json!({ "action": "add", "scope": "default", "text": "このリポジトリは just test で検証する" });
    ok(&case.tool(Some("ene"), "context_memory", memo).await);
    let learned =
        json!({ "action": "create", "name": "rust-fix", "description": "直し方", "body": "手順" });
    ok(&case.tool(Some("ene"), "skill_manage", learned).await);
    case.action(
        "skill.save",
        json!({ "name": "release", "description": "配布", "body": "手順" }),
    )
    .await?;
    assert_eq!(
        case.host
            .documents()
            .values()
            .filter(|document| document.companion_id.is_none())
            .count(),
        1,
        "one memory is shared"
    );
    assert_ne!(memory_id(case, "星を見るのが好き"), "");
    Ok(())
}

/// One `SKILL.md` as it stands on disk, relative to the plugin's data directory.
fn raw_skill(case: &Case, relative: &str) -> String {
    let path = case.dir().join(relative);
    let Ok(text) = std::fs::read_to_string(&path) else {
        panic!("reading {} failed", path.display());
    };
    text
}
