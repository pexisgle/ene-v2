//! Whole JSON records: revisions, all-or-nothing replacement, and the rows a
//! replacement is not allowed to delete.

mod support;

use ene_store::CoreStore;
use ene_store::StoreError;
use ene_store::records::RecordReplacement;
use serde::{Deserialize, Serialize};
use support::{NOW, TestResult};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Prefs {
    volume: u32,
}

fn replacement(id: &str, expected_revision: u64, volume: u32) -> RecordReplacement<Prefs> {
    RecordReplacement {
        id: id.to_owned(),
        expected_revision,
        value: Prefs { volume },
    }
}

async fn volumes(store: &CoreStore, ids: &[&str]) -> TestResult<Vec<(u64, u32)>> {
    let mut found = Vec::new();
    for id in ids {
        let record = store
            .get_record::<Prefs>("prefs", id)
            .await?
            .ok_or("record missing")?;
        found.push((record.revision, record.value.volume));
    }
    Ok(found)
}

#[tokio::test]
async fn a_record_roundtrips_and_refuses_a_moved_revision() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    let first = store
        .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
        .await?;
    assert_eq!(first, 1);
    assert_eq!(
        store
            .put_record("prefs", "ene", first, &Prefs { volume: 4 }, NOW)
            .await?,
        2
    );
    let stored = store
        .get_record::<Prefs>("prefs", "ene")
        .await?
        .ok_or("record missing")?;
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.value, Prefs { volume: 4 });
    assert_eq!(store.list_records::<Prefs>("prefs").await?.len(), 1);
    assert_eq!(store.list_records::<Prefs>("other").await?.len(), 0);

    for (id, expected, actual) in [("ene", 0, Some(2)), ("ene", 7, Some(2)), ("ghost", 3, None)] {
        assert!(
            matches!(
                store
                    .put_record("prefs", id, expected, &Prefs { volume: 9 }, NOW)
                    .await,
                Err(StoreError::RevisionMismatch {
                    expected: found_expected,
                    actual: found_actual
                }) if found_expected == expected && found_actual == actual
            ),
            "{id} at revision {expected}"
        );
    }
    assert_eq!(volumes(&store, &["ene"]).await?, [(2, 4)]);
    store.delete_record("prefs", "ene").await?;
    store.delete_record("prefs", "ene").await?;
    assert!(store.get_record::<Prefs>("prefs", "ene").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_replace_with_one_stale_revision_changes_no_row() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    store
        .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
        .await?;
    store
        .put_record("prefs", "mine", 0, &Prefs { volume: 5 }, NOW)
        .await?;
    let stale = store
        .replace_records(
            "prefs",
            vec![
                replacement("ene", 1, 4),
                replacement("mine", 7, 6),
                replacement("new", 0, 9),
            ],
            NOW,
            |_, _| true,
        )
        .await;
    assert!(matches!(
        stale,
        Err(StoreError::RevisionMismatch {
            expected: 7,
            actual: Some(1)
        })
    ));
    // Nothing moved: not the stale row, not the good one, and no new row.
    assert_eq!(volumes(&store, &["ene", "mine"]).await?, [(1, 3), (1, 5)]);
    assert!(store.get_record::<Prefs>("prefs", "new").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_good_replace_bumps_and_deletes_only_what_the_filter_allows() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for (id, volume) in [("ene", 3), ("mine", 5), ("keep", 7)] {
        store
            .put_record("prefs", id, 0, &Prefs { volume }, NOW)
            .await?;
    }
    store
        .replace_records(
            "prefs",
            vec![replacement("ene", 1, 4), replacement("new", 0, 9)],
            NOW,
            // The caller manages every row but the one it cannot name.
            |id, _| id != "keep",
        )
        .await?;
    assert_eq!(volumes(&store, &["ene", "new"]).await?, [(2, 4), (1, 9)]);
    assert!(
        store.get_record::<Prefs>("prefs", "mine").await?.is_none(),
        "an unnamed row the filter allows is deleted"
    );
    assert_eq!(
        volumes(&store, &["keep"]).await?,
        [(1, 7)],
        "a row the filter refuses stays untouched"
    );
    Ok(())
}
