//! Physical erasure against a real database file: after
//! `erase_conversation_history`, the erased text must be gone from the bytes
//! on disk, not only from the queries.

use ene_domain::id::{CompanionId, ConnectionId, MessageId, PluginId, TurnId};
use ene_domain::types::{Modality, Profile, SpeakerKind};
use ene_store::CoreStore;
use ene_store::companions::NewCompanion;
use ene_store::plugin_index::{PluginIndexDoc, PluginIndexQuery};
use ene_store::plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS};
use ene_store::timeline::NewMessage;
use ene_store::turns::{NewTurn, NewTurnStep, TurnStepKind};
use ene_store::usage::UsageIncrement;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const NOW: &str = "2026-01-01T00:00:00Z";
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

fn profile(name: &str) -> Profile {
    Profile {
        name: name.to_owned(),
        persona: String::new(),
        speech: String::new(),
        facets: Vec::new(),
        examples: Vec::new(),
        background: Vec::new(),
        expressions: Vec::new(),
    }
}

async fn make_companion(store: &CoreStore, id: &str) -> TestResult {
    store
        .put_companion(
            0,
            &NewCompanion {
                id: CompanionId::from(id),
                avatar_sha256: None,
                profile: profile(id),
                voices_json: "[]".to_owned(),
            },
            NOW,
        )
        .await?;
    Ok(())
}

async fn say(store: &CoreStore, text: &str, witnesses: &[&str]) -> TestResult {
    let witnesses: Vec<CompanionId> = witnesses.iter().map(|w| CompanionId::from(*w)).collect();
    store
        .append_message(
            &NewMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::User,
                companion_id: None,
                speaker_name: "user".to_owned(),
                turn_id: None,
                origin_utterance_id: None,
                origin_client_id: None,
                input: None,
                text: text.to_owned(),
                attachments_json: "[]".to_owned(),
                interrupted: false,
                internal_tool_json: None,
                created_at: NOW.to_owned(),
            },
            &witnesses,
        )
        .await?;
    Ok(())
}

/// A turn of `companion` whose response step holds reasoning text.
async fn make_turn(store: &CoreStore, id: &str, companion: &str, reasoning: &str) -> TestResult {
    store
        .create_turn(&NewTurn {
            id: TurnId::from(id),
            companion_id: CompanionId::from(companion),
            cause_kind: "user_message".to_owned(),
            cause_label: None,
            cause_text: None,
            utterance_id: None,
            client_id: None,
            state: "thinking".to_owned(),
            started_at: NOW.to_owned(),
        })
        .await?;
    store
        .append_turn_step(&NewTurnStep {
            turn_id: TurnId::from(id),
            position: 0,
            kind: TurnStepKind::Input,
            parts_json: "[]".to_owned(),
            connection_id: None,
            model: None,
        })
        .await?;
    store
        .append_turn_step(&NewTurnStep {
            turn_id: TurnId::from(id),
            position: 1,
            kind: TurnStepKind::Response,
            parts_json: format!("[{{\"type\":\"reasoning\",\"text\":\"{reasoning}\"}}]"),
            connection_id: Some(ConnectionId::from("conn")),
            model: Some("model".to_owned()),
        })
        .await?;
    Ok(())
}

/// The bytes of the database file and its write-ahead log, when it has one.
fn database_bytes(state_dir: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = std::fs::read(state_dir.join("ene.sqlite"))?;
    for suffix in ["ene.sqlite-wal", "ene.sqlite-shm"] {
        let path = state_dir.join(suffix);
        if path.exists() {
            bytes.extend(std::fs::read(path)?);
        }
    }
    Ok(bytes)
}

fn contains_text(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// One of every kind of row the store keeps, including a vector of the plugin
/// index so an erasure has a cached embedding to drop.
async fn store_everything(store: &CoreStore) -> TestResult {
    make_companion(store, "ene").await?;
    say(store, SECRET, &["ene"]).await?;
    say(store, "an ordinary message", &["ene"]).await?;
    make_turn(store, "t1", "ene", REASONING_SECRET).await?;
    let plugin = PluginId::from("ene.memory");
    store
        .kv_set(&plugin, "mind", DATA_CLASS_CONVERSATION, "{}", NOW)
        .await?;
    store
        .kv_set(&plugin, "volume", DATA_CLASS_SETTINGS, "3", NOW)
        .await?;
    store
        .put_plugin_index(
            &plugin,
            &PluginIndexDoc::new("memory-1", INDEX_SECRET)
                .of_companion(&CompanionId::from("ene"))
                .with_embedding(vec![0.25, 0.5], "test-space"),
            NOW,
        )
        .await?;
    store
        .put_plugin_index(
            &plugin,
            &PluginIndexDoc::new("setting", SETTING_TEXT).as_setting(),
            NOW,
        )
        .await?;
    store
        .put_record("policy", "one", 0, &"keep me", NOW)
        .await?;
    store
        .record_usage(&UsageIncrement {
            day: "2026-01-01".to_owned(),
            slot: "head".to_owned(),
            companion_id: CompanionId::from("ene"),
            connection_id: ConnectionId::from("conn"),
            model_id: "model".to_owned(),
            modality: Modality::Language,
            calls: 1,
            unknown_calls: 0,
            input_tokens: 10,
            cached_input_tokens: 0,
            output_tokens: 5,
            audio_seconds: 0.0,
            tts_characters: 0,
            cost_usd: None,
            cost_is_estimate: false,
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn erasure_removes_the_text_from_the_disk() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    store_everything(&store).await?;
    let plugin = PluginId::from("ene.memory");
    let vector_query = PluginIndexQuery::vector(vec![0.25, 0.5], "test-space", 10);

    // Before the erasure the secrets are on disk, so the test can fail.
    let before = database_bytes(state.path())?;
    for text in [SECRET, REASONING_SECRET, INDEX_SECRET] {
        assert!(contains_text(&before, text), "{text} must be on disk first");
    }
    // A vector search loads the cached embeddings before the erasure.
    assert_eq!(
        store
            .search_plugin_index(&plugin, &vector_query)
            .await?
            .len(),
        1
    );

    store.erase_conversation_history(None).await?;

    // After it, neither the database file nor the WAL holds the text,
    // including the turn steps' reasoning and the plugin index text.
    let after = database_bytes(state.path())?;
    for (text, what) in [
        (SECRET, "erased text"),
        (REASONING_SECRET, "erased reasoning text"),
        (INDEX_SECRET, "erased index text"),
    ] {
        assert!(
            !contains_text(&after, text),
            "{what} is still on disk after the checkpoint"
        );
    }

    // What an erasure keeps is still there and readable.
    assert_eq!(
        store
            .list_history(None, None, None, 10)
            .await?
            .messages
            .len(),
        0
    );
    assert!(store.kv_get(&plugin, "mind").await?.is_none());
    assert_eq!(
        store
            .kv_get(&plugin, "volume")
            .await?
            .map(|entry| entry.value_json),
        Some("3".to_owned())
    );
    assert!(store.get_plugin_index(&plugin, "memory-1").await?.is_none());
    let setting = store
        .get_plugin_index(&plugin, "setting")
        .await?
        .ok_or("the settings-class index row must survive")?;
    assert_eq!(setting.text, SETTING_TEXT);
    assert!(contains_text(&after, SETTING_TEXT));
    // The erased embedding does not come back out of the in-memory cache.
    assert_eq!(
        store
            .search_plugin_index(&plugin, &vector_query)
            .await?
            .len(),
        0
    );
    assert_eq!(
        store
            .search_plugin_index(&plugin, &PluginIndexQuery::full_text("swordfish", 10))
            .await?
            .len(),
        0
    );
    assert_eq!(
        store
            .get_record::<String>("policy", "one")
            .await?
            .map(|record| record.value),
        Some("keep me".to_owned())
    );
    assert_eq!(store.list_companions().await?.len(), 1);
    assert_eq!(store.query_usage(None, None).await?.len(), 1);
    // The turn and its steps went with the conversation data.
    assert_eq!(
        store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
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
    make_companion(&store, "ene").await?;
    make_companion(&store, "mio").await?;
    say(&store, SECRET, &["ene"]).await?;
    say(&store, "mio keeps this", &["mio"]).await?;
    make_turn(&store, "t1", "ene", REASONING_SECRET).await?;
    make_turn(&store, "t2", "mio", "mio reasoning that survives").await?;
    let plugin = PluginId::from("ene.memory");
    for (id, text, companion) in [
        ("ene-memory", INDEX_SECRET, "ene"),
        ("mio-memory", MIO_MEMORY, "mio"),
    ] {
        store
            .put_plugin_index(
                &plugin,
                &PluginIndexDoc::new(id, text).of_companion(&CompanionId::from(companion)),
                NOW,
            )
            .await?;
    }

    store
        .erase_conversation_history(Some(&CompanionId::from("ene")))
        .await?;

    let after = database_bytes(state.path())?;
    for (text, what) in [
        (SECRET, "erased text"),
        (REASONING_SECRET, "erased reasoning text"),
        (INDEX_SECRET, "erased index text"),
    ] {
        assert!(
            !contains_text(&after, text),
            "{what} is still on disk after the checkpoint"
        );
    }
    // The other companion's history, turns and memory survive.
    let mio = store
        .list_history(Some(&CompanionId::from("mio")), None, None, 10)
        .await?;
    assert_eq!(mio.messages.len(), 1);
    assert_eq!(mio.messages[0].text, "mio keeps this");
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
            .get_plugin_index(&plugin, "ene-memory")
            .await?
            .is_none()
    );
    let kept = store
        .get_plugin_index(&plugin, "mio-memory")
        .await?
        .ok_or("the other companion's memory must survive")?;
    assert_eq!(kept.text, MIO_MEMORY);
    assert!(contains_text(&after, MIO_MEMORY));
    Ok(())
}
