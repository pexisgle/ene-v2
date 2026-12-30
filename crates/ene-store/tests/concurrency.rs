//! One writer and many readers over one file: a write never waits for a read,
//! and reads never wait for each other.

mod support;

use ene_domain::id::CompanionId;
use ene_store::CoreStore;
use ene_store::StoreError;
use support::{TestResult, add_companion, say};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_and_many_reads_run_at_the_same_time() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;
    add_companion(&store, "ene").await?;
    for index in 0..5 {
        say(&store, &format!("before {index}"), &["ene"]).await?;
    }

    // Eight readers read the timeline and the search while the one writer appends.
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
                        &support::said(&format!("during {index}")),
                        &support::ids(&["ene"]),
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
    assert_eq!(support::texts(&store, None).await?.len(), 10);
    assert_eq!(
        store
            .search_companion_history(&CompanionId::from("ene"), "during", 50)
            .await?
            .len(),
        5
    );
    Ok(())
}
