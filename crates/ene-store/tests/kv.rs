//! The plugin key-value storage: prefixes, compare-and-set, and what an erasure
//! keeps.

mod support;

use ene_domain::id::PluginId;
use ene_store::CoreStore;
use ene_store::plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS};
use support::{NOW, TestResult};

fn plugin() -> PluginId {
    PluginId::from("ene.memory")
}

#[tokio::test]
async fn values_roundtrip_and_list_by_prefix() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for (key, data_class, value) in [
        ("mind/current", DATA_CLASS_CONVERSATION, "\"calm\""),
        ("mind/growth", DATA_CLASS_CONVERSATION, "{}"),
        ("settings/volume", DATA_CLASS_SETTINGS, "3"),
    ] {
        store.kv_set(&plugin(), key, data_class, value, NOW).await?;
    }
    let entry = store
        .kv_get(&plugin(), "mind/current")
        .await?
        .ok_or("entry")?;
    assert_eq!(entry.value_json, "\"calm\"");
    assert_eq!(entry.data_class, DATA_CLASS_CONVERSATION);
    assert_eq!(store.kv_list(&plugin(), None).await?.len(), 3);
    let mind = store.kv_list(&plugin(), Some("mind/")).await?;
    assert_eq!(mind.len(), 2);
    assert_eq!(mind[0].key, "mind/current");
    store
        .kv_set(&plugin(), "100%|done", DATA_CLASS_SETTINGS, "1", NOW)
        .await?;
    assert_eq!(store.kv_list(&plugin(), Some("100%")).await?.len(), 1);
    assert_eq!(
        store
            .kv_list(&PluginId::from("ene.other"), None)
            .await?
            .len(),
        0
    );
    store.kv_delete(&plugin(), "mind/current").await?;
    store.kv_delete(&plugin(), "mind/current").await?;
    assert!(store.kv_get(&plugin(), "mind/current").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_compare_and_set_applies_only_when_the_value_still_holds() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    let stored = |store: &CoreStore| {
        let store = store.clone();
        async move {
            Ok::<_, ene_store::StoreError>(
                store
                    .kv_get(&plugin(), "mind")
                    .await?
                    .map(|entry| (entry.data_class, entry.value_json)),
            )
        }
    };

    assert!(
        store
            .kv_compare_and_set(
                &plugin(),
                "mind",
                None,
                Some((DATA_CLASS_SETTINGS, "{\"mood\":1}")),
                NOW
            )
            .await?,
        "an absent key matches an absent expectation"
    );
    assert_eq!(
        stored(&store).await?,
        Some((DATA_CLASS_SETTINGS.to_owned(), "{\"mood\":1}".to_owned())),
        "the data class the caller named is the one stored"
    );

    assert!(
        !store
            .kv_compare_and_set(
                &plugin(),
                "mind",
                Some("{\"mood\":2}"),
                Some((DATA_CLASS_SETTINGS, "{\"mood\":3}")),
                NOW
            )
            .await?
    );
    assert_eq!(
        stored(&store).await?,
        Some((DATA_CLASS_SETTINGS.to_owned(), "{\"mood\":1}".to_owned()))
    );

    // The same value, spelled another way, still matches: JSON, not its text.
    assert!(
        store
            .kv_compare_and_set(
                &plugin(),
                "mind",
                Some("{ \"mood\" : 1 }"),
                Some((DATA_CLASS_CONVERSATION, "{\"mood\":9}")),
                NOW
            )
            .await?,
        "a differently spelled equal value still matches"
    );
    assert_eq!(
        stored(&store).await?,
        Some((
            DATA_CLASS_CONVERSATION.to_owned(),
            "{\"mood\":9}".to_owned()
        ))
    );

    // A delete needs the same comparison, so forgetting it twice fails.
    assert!(
        store
            .kv_compare_and_set(&plugin(), "mind", Some("{\"mood\":9}"), None, NOW)
            .await?,
        "a matched delete applies"
    );
    assert!(store.kv_get(&plugin(), "mind").await?.is_none());
    assert!(
        !store
            .kv_compare_and_set(&plugin(), "mind", Some("{\"mood\":9}"), None, NOW)
            .await?,
        "a delete of a key that is already gone changes nothing"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_writers_of_one_key_answer_exactly_one_winner() -> TestResult {
    let state = tempfile::tempdir()?;
    let store = CoreStore::open(state.path()).await?;

    // Both compare against the absent key, so only one may create it.
    let (first, second) = (store.clone(), store.clone());
    let (key, plugin_id) = (plugin(), plugin());
    let (left, right) = tokio::join!(
        first.kv_compare_and_set(
            &key,
            "mind",
            None,
            Some((DATA_CLASS_SETTINGS, "\"left\"")),
            NOW
        ),
        second.kv_compare_and_set(
            &plugin_id,
            "mind",
            None,
            Some((DATA_CLASS_SETTINGS, "\"right\"")),
            NOW
        )
    );
    let winners = [left?, right?]
        .into_iter()
        .filter(|applied| *applied)
        .count();
    assert_eq!(winners, 1, "exactly one writer created the key");

    assert!(
        !store
            .kv_compare_and_set(
                &plugin(),
                "mind",
                None,
                Some((DATA_CLASS_SETTINGS, "\"third\"")),
                NOW
            )
            .await?,
        "the key exists now, so an absent expectation no longer holds"
    );
    let stored = store
        .kv_get(&plugin(), "mind")
        .await?
        .map_or_else(|| "nothing was stored".to_owned(), |entry| entry.value_json);
    assert!(
        stored == "\"left\"" || stored == "\"right\"",
        "the stored value is one of the two winners': {stored}"
    );
    Ok(())
}

#[tokio::test]
async fn erasing_conversation_data_keeps_settings() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    store
        .kv_set(&plugin(), "mind", DATA_CLASS_CONVERSATION, "{}", NOW)
        .await?;
    store
        .kv_set(&plugin(), "volume", DATA_CLASS_SETTINGS, "3", NOW)
        .await?;
    assert_eq!(store.erase_plugin_kv(&plugin(), true).await?, 1);
    assert!(store.kv_get(&plugin(), "mind").await?.is_none());
    assert!(store.kv_get(&plugin(), "volume").await?.is_some());
    assert_eq!(store.erase_plugin_kv(&plugin(), false).await?, 1);
    assert_eq!(store.kv_list(&plugin(), None).await?.len(), 0);
    Ok(())
}
