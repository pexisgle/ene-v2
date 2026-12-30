//! Physical erasure against a real database file: after
//! `erase_conversation_history`, the erased text must be gone from the bytes on
//! disk, not only from the queries, and no cached vector may outlive its row.

mod support;

use ene_domain::id::{CompanionId, PluginId};
use ene_store::CoreStore;
use ene_store::plugin_index::{PluginIndexDoc, PluginIndexQuery};
use ene_store::plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS};
use support::{NOW, TestResult, add_companion, contains_text, database_bytes, reasoning_turn, say};

/// A string that must never survive an erasure on disk.
const SECRET: &str = "the launch code is swordfish-7391";
/// Reasoning text of a turn step, which must never survive an erasure either.
const REASONING_SECRET: &str = "chain-of-thought: the vault combination is 12-88-41";
/// The text of one plugin index document, which must not survive either: the
/// index is erased in the same transaction as the messages it came from.
const INDEX_SECRET: &str = "the remembered errand: swordfish memory 9182";
/// The text of a `settings`-class index document, which an erasure keeps.
const SETTING_TEXT: &str = "kept setting memory";
/// The memory of the companion an erasure keeps.
const MIO_MEMORY: &str = "mio keeps this memory";
/// The three texts an erasure of the whole conversation must remove.
const ERASED: [(&str, &str); 3] = [
    (SECRET, "erased text"),
    (REASONING_SECRET, "erased reasoning text"),
    (INDEX_SECRET, "erased index text"),
];

fn plugin() -> PluginId {
    PluginId::from("ene.memory")
}

fn memory(id: &str, text: &str, companion: &str) -> PluginIndexDoc {
    PluginIndexDoc {
        companion_id: Some(CompanionId::from(companion)),
        ..PluginIndexDoc::new(id, text)
    }
}

/// A full-text query for `text`.
fn text_query(text: &str) -> PluginIndexQuery {
    PluginIndexQuery {
        text: Some(text.to_owned()),
        limit: 10,
        ..PluginIndexQuery::default()
    }
}

#[tokio::test]
async fn erasure_removes_the_text_from_the_disk() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    say(&store, SECRET, &["ene"]).await?;
    say(&store, "an ordinary message", &["ene"]).await?;
    reasoning_turn(&store, "t1", "ene", REASONING_SECRET).await?;
    let embedded = PluginIndexDoc {
        embedding: Some(vec![0.25, 0.5]),
        embedding_space_id: Some("test-space".to_owned()),
        ..memory("memory-1", INDEX_SECRET, "ene")
    };
    store.put_plugin_index(&plugin(), &embedded, NOW).await?;
    store
        .put_plugin_index(
            &plugin(),
            &PluginIndexDoc {
                data_class: DATA_CLASS_SETTINGS.to_owned(),
                ..PluginIndexDoc::new("setting", SETTING_TEXT)
            },
            NOW,
        )
        .await?;
    store
        .kv_set(&plugin(), "mind", DATA_CLASS_CONVERSATION, "{}", NOW)
        .await?;
    store
        .kv_set(&plugin(), "volume", DATA_CLASS_SETTINGS, "3", NOW)
        .await?;
    store
        .put_record("policy", "one", 0, &"keep me", NOW)
        .await?;
    store
        .record_usage(&support::usage_row("2026-01-01"))
        .await?;
    let by_vector = PluginIndexQuery {
        embedding: Some(vec![0.25, 0.5]),
        embedding_space_id: Some("test-space".to_owned()),
        limit: 10,
        ..PluginIndexQuery::default()
    };

    let before = database_bytes(state.path())?;
    for (text, what) in ERASED {
        assert!(contains_text(&before, text), "{what} must be on disk first");
    }
    assert_eq!(
        store
            .search_plugin_index(&plugin(), &by_vector)
            .await?
            .len(),
        1
    );

    store.erase_conversation_history(None).await?;

    let after = database_bytes(state.path())?;
    for (text, what) in ERASED {
        assert!(
            !contains_text(&after, text),
            "{what} is still on disk after the checkpoint"
        );
    }
    // The search tables keep lowercased words rather than the text as written.
    assert!(contains_text(&before, "swordfish"));
    assert!(
        !contains_text(&after, "swordfish"),
        "a search table still holds an erased word"
    );
    assert_eq!(store.kv_get(&plugin(), "mind").await?, None);
    assert_eq!(
        store
            .kv_get(&plugin(), "volume")
            .await?
            .map(|entry| entry.value_json),
        Some("3".to_owned()),
        "a setting is kept"
    );
    let setting = store
        .get_plugin_index(&plugin(), "setting")
        .await?
        .ok_or("the settings-class index row must survive")?;
    assert_eq!(setting.text, SETTING_TEXT);
    assert!(contains_text(&after, SETTING_TEXT));
    assert_eq!(
        store
            .get_record::<String>("policy", "one")
            .await?
            .map(|record| record.value),
        Some("keep me".to_owned())
    );
    assert_eq!(store.list_companions().await?.len(), 1);
    assert_eq!(store.query_usage(None, None).await?.len(), 1);
    // Neither search table answers for the erased text any more, and the erased
    // embedding never comes back out of the vector cache.
    for query in ["swordfish", "launch code", "vault combination"] {
        assert_eq!(
            store
                .search_plugin_index(&plugin(), &text_query(query))
                .await?
                .len(),
            0,
            "the plugin index still answers for {query}"
        );
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("ene"), query, 10)
                .await?
                .len(),
            0,
            "the message index still answers for {query}"
        );
    }
    assert_eq!(
        store
            .search_plugin_index(&plugin(), &by_vector)
            .await?
            .len(),
        0
    );
    Ok(())
}

#[tokio::test]
async fn erasing_one_companion_removes_its_text_from_the_disk() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    say(&store, SECRET, &["ene"]).await?;
    say(&store, "mio keeps this", &["mio"]).await?;
    // A message both companions witnessed belongs to mio too, so it stays.
    say(&store, "shared with mio", &["ene", "mio"]).await?;
    reasoning_turn(&store, "t1", "ene", REASONING_SECRET).await?;
    reasoning_turn(&store, "t2", "mio", "mio reasoning that survives").await?;
    for (id, text, companion) in [
        ("ene-memory", INDEX_SECRET, "ene"),
        ("mio-memory", MIO_MEMORY, "mio"),
    ] {
        store
            .put_plugin_index(&plugin(), &memory(id, text, companion), NOW)
            .await?;
    }

    for companion in ["ene", "mio"] {
        store
            .enqueue_inbox_item(&support::inbox_item(companion, companion), NOW)
            .await?;
    }

    store
        .erase_conversation_history(Some(&CompanionId::from("ene")))
        .await?;

    let after = database_bytes(state.path())?;
    for (text, what) in ERASED {
        assert!(
            !contains_text(&after, text),
            "{what} is still on disk after the checkpoint"
        );
    }
    assert!(!contains_text(&after, "swordfish"));
    for (companion, left) in [("ene", 0), ("mio", 1)] {
        assert_eq!(
            store.list_inbox(&CompanionId::from(companion)).await?.len(),
            left,
            "the undelivered news of {companion}"
        );
    }
    // The other companion's history, turns and memory survive the erasure.
    assert_eq!(
        support::texts(&store, Some("mio")).await?,
        ["mio keeps this", "shared with mio"]
    );
    assert_eq!(
        support::texts(&store, Some("ene")).await?,
        Vec::<String>::new()
    );
    assert_eq!(
        support::texts(&store, None).await?,
        ["mio keeps this", "shared with mio"],
        "what no other companion witnessed left the master log"
    );
    let mio_turns = store
        .list_turns_with_steps(&CompanionId::from("mio"), None)
        .await?;
    assert_eq!(mio_turns.len(), 1);
    assert_eq!(mio_turns[0].1.len(), 2);
    assert_eq!(
        store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?
            .len(),
        0
    );
    assert!(
        store
            .get_plugin_index(&plugin(), "ene-memory")
            .await?
            .is_none()
    );
    let kept = store
        .get_plugin_index(&plugin(), "mio-memory")
        .await?
        .ok_or("the other companion's memory must survive")?;
    assert_eq!(kept.text, MIO_MEMORY);
    assert!(contains_text(&after, MIO_MEMORY));
    Ok(())
}

#[tokio::test]
async fn erasing_one_plugins_data_removes_its_text_from_the_disk() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    store
        .put_plugin_index(&plugin(), &memory("memory-1", INDEX_SECRET, "ene"), NOW)
        .await?;
    store
        .kv_set(
            &plugin(),
            "mind",
            DATA_CLASS_CONVERSATION,
            &format!("\"{SECRET}\""),
            NOW,
        )
        .await?;

    store.erase_plugin_kv(&plugin(), false).await?;
    store.erase_plugin_index(&plugin(), true).await?;

    let after = database_bytes(state.path())?;
    for text in [SECRET, INDEX_SECRET, "swordfish"] {
        assert!(!contains_text(&after, text), "{text} is still on disk");
    }
    Ok(())
}
