//! Fixtures shared by the store's integration tests.
#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]
#![expect(
    unreachable_pub,
    reason = "shared integration test helpers are imported via private mod support"
)]

use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::{Modality, Profile, SpeakerKind};
use ene_store::CoreStore;
use ene_store::companions::NewCompanion;
use ene_store::inbox::NewInboxItem;
use ene_store::timeline::{HistoryPage, NewMessage, StoredMessage};
use ene_store::turns::{NewTurn, TurnMessage, TurnStepKind, TurnStepRecord};
use ene_store::usage::UsageRow;

pub type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub const NOW: &str = "2026-01-01T00:00:00Z";
pub const LATER: &str = "2026-01-01T00:00:01Z";

pub fn profile(name: &str) -> Profile {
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

pub fn companion(id: &str) -> NewCompanion {
    NewCompanion {
        id: CompanionId::from(id),
        avatar_sha256: None,
        profile: profile(id),
    }
}

pub async fn add_companion(store: &CoreStore, id: &str) -> TestResult {
    store.put_companion(0, &companion(id), NOW).await?;
    Ok(())
}

/// One undelivered item of one companion.
pub fn inbox_item(id: &str, companion: &str) -> NewInboxItem {
    NewInboxItem {
        id: id.to_owned(),
        companion_id: CompanionId::from(companion),
        kind: "stimulus".to_owned(),
        payload_json: "{\"text\":\"hello\"}".to_owned(),
        ttl_at: None,
    }
}

pub fn ids(witnesses: &[&str]) -> Vec<CompanionId> {
    witnesses.iter().map(|id| CompanionId::from(*id)).collect()
}

/// One message of the person, before it is appended.
pub fn said(text: &str) -> NewMessage {
    NewMessage {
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
    }
}

/// One message of the person in the master log, witnessed by `witnesses`.
pub async fn say(store: &CoreStore, text: &str, witnesses: &[&str]) -> TestResult<StoredMessage> {
    Ok(store.append_message(&said(text), &ids(witnesses)).await?)
}

/// One message `author` spoke itself.
pub async fn answer(
    store: &CoreStore,
    author: &str,
    text: &str,
    witnesses: &[&str],
) -> TestResult<StoredMessage> {
    let message = NewMessage {
        speaker_kind: SpeakerKind::Companion,
        companion_id: Some(CompanionId::from(author)),
        speaker_name: author.to_owned(),
        ..said(text)
    };
    Ok(store.append_message(&message, &ids(witnesses)).await?)
}

/// A turn woken by something other than the person's words.
pub fn new_turn(id: &str, companion: &str) -> NewTurn {
    NewTurn {
        id: ene_domain::id::TurnId::from(id),
        companion_id: CompanionId::from(companion),
        cause_kind: "time.idle".to_owned(),
        cause_label: Some("murmur".to_owned()),
        cause_text: Some("hello".to_owned()),
        utterance_id: None,
        client_id: None,
        message: None,
        local_only: false,
        input_json: "[]".to_owned(),
        state: "thinking".to_owned(),
        started_at: NOW.to_owned(),
    }
}

/// A turn answering `message`.
pub fn answering(id: &str, companion: &str, message: &StoredMessage) -> NewTurn {
    NewTurn {
        cause_kind: "user.text".to_owned(),
        message: Some(TurnMessage {
            id: message.id.clone(),
            seq: message.seq,
        }),
        ..new_turn(id, companion)
    }
}

pub fn step(turn_id: &str, position: i64, kind: TurnStepKind) -> TurnStepRecord {
    TurnStepRecord {
        turn_id: ene_domain::id::TurnId::from(turn_id),
        position,
        kind,
        parts_json: "[]".to_owned(),
        connection_id: None,
        model: None,
    }
}

/// A turn of `companion` whose response step holds `reasoning`.
pub async fn reasoning_turn(
    store: &CoreStore,
    id: &str,
    companion: &str,
    reasoning: &str,
) -> TestResult {
    store.create_turn(&new_turn(id, companion)).await?;
    let parts = serde_json::json!([{ "type": "reasoning", "text": reasoning }]);
    store
        .append_turn_step(&TurnStepRecord {
            parts_json: parts.to_string(),
            ..step(id, 1, TurnStepKind::Response)
        })
        .await?;
    Ok(())
}

/// The texts of one page of a companion's timeline, or of the master log.
pub async fn texts(store: &CoreStore, companion: Option<&str>) -> TestResult<Vec<String>> {
    let companion = companion.map(CompanionId::from);
    let page: HistoryPage = store
        .list_history(companion.as_ref(), None, None, 500)
        .await?;
    Ok(page
        .messages
        .into_iter()
        .map(|message| message.text)
        .collect())
}

/// One counted model call of `day`, with nothing else on it.
pub fn usage_row(day: &str) -> UsageRow {
    UsageRow {
        day: day.to_owned(),
        slot: "head".to_owned(),
        companion_id: CompanionId::from("ene"),
        connection_id: ene_domain::id::ConnectionId::from("openai"),
        model_id: "gpt-4o".to_owned(),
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
    }
}

/// The file a database keeps its pages in.
pub fn database_bytes(state_dir: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = std::fs::read(state_dir.join("ene.sqlite"))?;
    for suffix in ["ene.sqlite-wal", "ene.sqlite-shm"] {
        let path = state_dir.join(suffix);
        if path.exists() {
            bytes.extend(std::fs::read(path)?);
        }
    }
    Ok(bytes)
}

pub fn contains_text(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}
