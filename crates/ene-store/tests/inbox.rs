//! A companion's inbox: one row per undelivered item, its attempts and its next
//! attempt.

mod support;

use ene_domain::id::CompanionId;
use ene_store::CoreStore;
use support::{LATER, NOW, TestResult, inbox_item as item};

#[tokio::test]
async fn a_repeated_item_is_not_duplicated_and_a_deferred_attempt_counts() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    let ene = CompanionId::from("ene");
    store.enqueue_inbox_item(&item("i1", "ene"), NOW).await?;
    store.enqueue_inbox_item(&item("i1", "ene"), LATER).await?;
    store.enqueue_inbox_item(&item("i2", "mio"), NOW).await?;
    let rows = store.list_inbox(&ene).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].created_at, NOW,
        "the repeated insert changed nothing"
    );
    assert_eq!(rows[0].attempts, 0);

    store.defer_inbox_item("i1", LATER).await?;
    store.defer_inbox_item("i1", LATER).await?;
    store.defer_inbox_item("ghost", LATER).await?;
    let rows = store.list_inbox(&ene).await?;
    assert_eq!(rows.len(), 1, "an unknown id changes nothing");
    assert_eq!(rows[0].attempts, 2);
    assert_eq!(rows[0].next_attempt_at.as_deref(), Some(LATER));

    store.delete_inbox_item("i1").await?;
    store.delete_inbox_item("i1").await?;
    assert_eq!(store.list_inbox(&ene).await?.len(), 0);
    assert_eq!(store.list_inbox(&CompanionId::from("mio")).await?.len(), 1);
    Ok(())
}
