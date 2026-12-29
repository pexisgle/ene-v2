//! Online backup against a real database file: the copy is consistent, it
//! lands at the destination only when it is complete, and it opens as an
//! ordinary database afterwards.

use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::{Profile, SpeakerKind};
use ene_store::CoreStore;
use ene_store::companions::NewCompanion;
use ene_store::timeline::NewMessage;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const NOW: &str = "2026-01-01T00:00:00Z";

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

async fn say(store: &CoreStore, text: &str) -> TestResult {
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
            &[CompanionId::from("ene")],
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_backup_opens_as_a_database_holding_what_was_stored() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    make_companion(&store, "ene").await?;
    say(&store, "a message before the backup").await?;

    // The copy goes into its own state directory under the core file name, so
    // it opens exactly like the host's own database.
    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    let size = store.backup_to(&dest).await?;
    assert!(size > 0);
    assert_eq!(size, std::fs::metadata(&dest)?.len());
    // The half-written file is gone: only the finished copy is left.
    assert!(!copy.path().join("ene.sqlite.partial").exists());

    // The host keeps working after the backup without waiting for it.
    say(&store, "a message after the backup").await?;

    // The copy reads back what it was taken from, and nothing newer.
    let restored = CoreStore::open(copy.path()).await?;
    assert_eq!(restored.list_companions().await?.len(), 1);
    let history = restored.list_history(None, None, None, 10).await?;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].text, "a message before the backup");
    // It is a real database, not a read-only dump.
    say(&restored, "said to the copy").await?;
    assert_eq!(
        restored
            .list_history(None, None, None, 10)
            .await?
            .messages
            .len(),
        2
    );
    assert_eq!(
        store
            .list_history(None, None, None, 10)
            .await?
            .messages
            .len(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn a_backup_of_an_in_memory_store_reaches_the_file() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    make_companion(&store, "ene").await?;
    say(&store, "said in memory").await?;

    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    assert!(store.backup_to(&dest).await? > 0);

    // A second backup over an existing copy replaces it in place.
    let again = store.backup_to(&dest).await?;
    assert_eq!(again, std::fs::metadata(&dest)?.len());

    let restored = CoreStore::open(copy.path()).await?;
    let history = restored.list_history(None, None, None, 10).await?;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].text, "said in memory");
    Ok(())
}

#[tokio::test]
async fn writes_proceed_concurrently_with_a_file_backup() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    make_companion(&store, "ene").await?;
    for i in 0..50 {
        say(&store, &format!("seed message {i}")).await?;
    }

    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    let backup_store = store.clone();
    let backup_task = tokio::spawn(async move { backup_store.backup_to(&dest).await });
    // Writes must not deadlock or stall waiting on the writer mutex.
    say(&store, "concurrent write").await?;
    let size = backup_task.await??;
    assert!(size > 0);
    assert_eq!(
        store
            .list_history(None, None, None, 100)
            .await?
            .messages
            .len(),
        51
    );
    Ok(())
}
