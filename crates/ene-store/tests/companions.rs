//! Companions: optimistic revisions, presence handoff, and what deleting one
//! takes with it.

mod support;

use ene_domain::id::{ClientId, CompanionId};
use ene_store::CoreStore;
use ene_store::StoreError;
use ene_store::inbox::NewInboxItem;
use ene_store::timeline::SummaryRecord;
use support::{LATER, NOW, TestResult, add_companion, answer, companion, say, texts};

#[tokio::test]
async fn a_companion_roundtrips_and_locks_optimistically() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    let revision = store.put_companion(0, &companion("ene"), NOW).await?;
    assert_eq!(revision, 1);
    assert!(matches!(
        store.put_companion(0, &companion("ene"), NOW).await,
        Err(StoreError::RevisionMismatch {
            expected: 0,
            actual: Some(1)
        })
    ));
    assert!(matches!(
        store.put_companion(5, &companion("ene"), NOW).await,
        Err(StoreError::RevisionMismatch {
            expected: 5,
            actual: Some(1)
        })
    ));
    assert_eq!(store.put_companion(1, &companion("ene"), LATER).await?, 2);
    let stored = store.get_companion(&CompanionId::from("ene")).await?;
    let stored = stored.ok_or("companion missing")?;
    assert_eq!(stored.profile.name, "ene");
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.presence_epoch, 0);
    assert_eq!(store.list_companions().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn presence_handoff_counts_epochs() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    let ene = CompanionId::from("ene");
    let client = ClientId::from("desktop");
    assert_eq!(
        store
            .set_companion_presence(&ene, Some(&client), false, NOW)
            .await?,
        1
    );
    // A handoff to nowhere counts too, so the previous holder lost it.
    assert_eq!(
        store
            .set_companion_presence(&ene, None, true, LATER)
            .await?,
        2
    );
    let stored = store
        .get_companion(&ene)
        .await?
        .ok_or("companion missing")?;
    assert_eq!(stored.presence_client_id, None);
    assert!(stored.dismissed);
    assert!(matches!(
        store
            .set_companion_presence(&CompanionId::from("ghost"), None, false, NOW)
            .await,
        Err(StoreError::NotFound(_))
    ));
    store
        .set_quiet_until(&ene, Some("2026-01-02T00:00:00Z"), LATER)
        .await?;
    let stored = store
        .get_companion(&ene)
        .await?
        .ok_or("companion missing")?;
    assert_eq!(stored.quiet_until.as_deref(), Some("2026-01-02T00:00:00Z"));
    store.set_quiet_until(&ene, None, LATER).await?;
    assert!(
        store
            .get_companion(&ene)
            .await?
            .ok_or("companion missing")?
            .quiet_until
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn deleting_a_companion_takes_only_its_exclusive_messages() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let shared = say(&store, "shared text", &["ene", "mio"]).await?;
    say(&store, "ene only text", &["ene"]).await?;
    store.create_turn(&support::new_turn("t1", "ene")).await?;
    store
        .delete_companion(&CompanionId::from("ene"), false, NOW)
        .await?;
    assert!(
        store
            .get_companion(&CompanionId::from("ene"))
            .await?
            .is_none()
    );
    assert_eq!(
        store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?
            .len(),
        0
    );
    // The shared message survives in the master log and mio's timeline.
    assert_eq!(texts(&store, None).await?, ["shared text"]);
    assert_eq!(texts(&store, Some("mio")).await?, ["shared text"]);
    let master = store.list_history(None, None, None, 10).await?;
    assert_eq!(master.messages[0].id, shared.id);
    Ok(())
}

#[tokio::test]
async fn a_deleted_companion_leaves_no_inbox_item_behind() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for id in ["ene", "mio"] {
        add_companion(&store, id).await?;
        store
            .enqueue_inbox_item(
                &NewInboxItem {
                    id: id.to_owned(),
                    companion_id: CompanionId::from(id),
                    kind: "stimulus".to_owned(),
                    payload_json: "{}".to_owned(),
                    ttl_at: None,
                },
                NOW,
            )
            .await?;
    }
    store
        .delete_companion(&CompanionId::from("ene"), false, NOW)
        .await?;
    assert_eq!(
        store.list_inbox(&CompanionId::from("ene")).await?.len(),
        0,
        "the inbox keeps a companion id without a foreign key"
    );
    assert_eq!(
        store.list_inbox(&CompanionId::from("mio")).await?[0].id,
        "mio"
    );
    Ok(())
}

#[tokio::test]
async fn deleting_shared_messages_leaves_other_timelines() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    add_companion(&store, "ene").await?;
    add_companion(&store, "mio").await?;
    let authored = answer(&store, "ene", "ene said this", &["ene", "mio"]).await?;
    store
        .save_summary(&SummaryRecord {
            companion_id: CompanionId::from("mio"),
            up_to_message_id: authored.id.clone(),
            up_to_message_seq: authored.seq,
            summary_text: "mio summary".to_owned(),
            updated_at: NOW.to_owned(),
        })
        .await?;
    store
        .delete_companion(&CompanionId::from("ene"), true, NOW)
        .await?;
    assert_eq!(texts(&store, None).await?, Vec::<String>::new());
    assert_eq!(texts(&store, Some("mio")).await?, Vec::<String>::new());
    assert!(
        store
            .get_summary(&CompanionId::from("mio"))
            .await?
            .is_none()
    );
    Ok(())
}
