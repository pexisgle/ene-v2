//! Online backup against a real database file: the copy is consistent, it lands
//! at the destination only when it is complete, and it opens as an ordinary
//! database afterwards.

mod support;

use ene_store::CoreStore;
use support::{TestResult, add_companion, say};

#[tokio::test]
async fn a_backup_opens_as_a_database_holding_what_was_stored() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    say(&store, "a message before the backup", &["ene"]).await?;

    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    let size = store.backup_to(&dest).await?;
    assert!(size > 0);
    assert_eq!(size, std::fs::metadata(&dest)?.len());
    assert!(!copy.path().join("ene.sqlite.partial").exists());

    say(&store, "a message after the backup", &["ene"]).await?;

    let restored = CoreStore::open(copy.path()).await?;
    assert_eq!(restored.list_companions().await?.len(), 1);
    assert_eq!(
        support::texts(&restored, None).await?,
        ["a message before the backup"]
    );
    say(&restored, "said to the copy", &["ene"]).await?;
    assert_eq!(support::texts(&restored, None).await?.len(), 2);
    assert_eq!(support::texts(&store, None).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_backup_of_an_in_memory_store_reaches_the_file() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    say(&store, "said in memory", &["ene"]).await?;

    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    assert!(store.backup_to(&dest).await? > 0);
    assert_eq!(
        store.backup_to(&dest).await?,
        std::fs::metadata(&dest)?.len()
    );

    let restored = CoreStore::open(copy.path()).await?;
    assert_eq!(support::texts(&restored, None).await?, ["said in memory"]);
    Ok(())
}

#[tokio::test]
async fn writes_proceed_concurrently_with_a_file_backup() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    for index in 0..50 {
        say(&store, &format!("seed message {index}"), &["ene"]).await?;
    }

    let copy = tempfile::tempdir()?;
    let dest = copy.path().join("ene.sqlite");
    let backup = store.clone();
    let backup_task = tokio::spawn(async move { backup.backup_to(&dest).await });
    // A write must not deadlock or stall waiting on the writer mutex.
    say(&store, "concurrent write", &["ene"]).await?;
    assert!(backup_task.await?? > 0);
    assert_eq!(support::texts(&store, None).await?.len(), 51);
    Ok(())
}
