//! One writer and many readers over one file: a write never waits for a read,
//! and reads never wait for each other.

use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::{Profile, SpeakerKind};
use ene_store::CoreStore;
use ene_store::StoreError;
use ene_store::companions::NewCompanion;
use ene_store::timeline::NewMessage;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const NOW: &str = "2026-01-01T00:00:00Z";

fn message(text: &str) -> NewMessage {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_and_many_reads_run_at_the_same_time() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    store
        .put_companion(
            0,
            &NewCompanion {
                id: CompanionId::from("ene"),
                avatar_sha256: None,
                profile: Profile {
                    name: "ene".to_owned(),
                    persona: String::new(),
                    speech: String::new(),
                    facets: Vec::new(),
                    examples: Vec::new(),
                    background: Vec::new(),
                    expressions: Vec::new(),
                },
                voices_json: "[]".to_owned(),
            },
            NOW,
        )
        .await?;
    for index in 0..5 {
        store
            .append_message(
                &message(&format!("before {index}")),
                &[CompanionId::from("ene")],
            )
            .await?;
    }

    // Eight readers walk the timeline and the search index while the one
    // writer keeps appending: none of them may wait for the others.
    let mut readers = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        readers.push(tokio::spawn(async move {
            for _ in 0..10 {
                store.list_history(None, None, None, 50).await?;
                store
                    .search_companion_history(&CompanionId::from("ene"), "before", 10)
                    .await?;
            }
            Ok::<(), StoreError>(())
        }));
    }
    let writer = {
        let store = store.clone();
        tokio::spawn(async move {
            for index in 0..5 {
                store
                    .append_message(
                        &message(&format!("during {index}")),
                        &[CompanionId::from("ene")],
                    )
                    .await?;
            }
            Ok::<(), StoreError>(())
        })
    };

    for reader in readers {
        reader.await??;
    }
    writer.await??;
    // Every message of both phases is there, and searchable.
    let history = store.list_history(None, None, None, 50).await?;
    assert_eq!(history.messages.len(), 10);
    assert_eq!(
        store
            .search_companion_history(&CompanionId::from("ene"), "during", 50)
            .await?
            .len(),
        5
    );
    Ok(())
}
