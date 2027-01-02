//! The shared plugin index: documents, Japanese and hybrid search, the filters,
//! paging and erasure.

mod support;

use ene_domain::id::{CompanionId, PluginId};
use ene_store::CoreStore;
use ene_store::plugin_index::{PluginIndexDoc, PluginIndexQuery};
use ene_store::plugin_kv::DATA_CLASS_SETTINGS;
use support::{NOW, TestResult};

fn plugin() -> PluginId {
    PluginId::from("ene.memory")
}

fn companion(id: &str) -> CompanionId {
    CompanionId::from(id)
}

/// A conversation document of no companion.
fn doc(id: &str, text: &str) -> PluginIndexDoc {
    PluginIndexDoc::new(id, text)
}

/// A document with an embedding of `space`.
fn vector_doc(id: &str, text: &str, vector: Vec<f32>, space: &str) -> PluginIndexDoc {
    PluginIndexDoc {
        embedding: Some(vector),
        embedding_space_id: Some(space.to_owned()),
        ..doc(id, text)
    }
}

/// The ids one search returns, in the order it ranks them.
async fn ids_of(store: &CoreStore, query: &PluginIndexQuery) -> TestResult<Vec<String>> {
    Ok(store
        .search_plugin_index(&plugin(), query)
        .await?
        .into_iter()
        .map(|hit| hit.id)
        .collect())
}

/// The same ids, sorted, for a search whose order is not the point.
async fn found(store: &CoreStore, query: &PluginIndexQuery) -> TestResult<Vec<String>> {
    let mut ids = ids_of(store, query).await?;
    ids.sort();
    Ok(ids)
}

/// A full-text query for `text`.
fn text_query(text: &str, limit: u32) -> PluginIndexQuery {
    PluginIndexQuery {
        text: Some(text.to_owned()),
        limit,
        ..PluginIndexQuery::default()
    }
}

/// A vector query for `vector` in `space`.
fn vector_query(vector: Vec<f32>, space: &str, limit: u32) -> PluginIndexQuery {
    PluginIndexQuery {
        embedding: Some(vector),
        embedding_space_id: Some(space.to_owned()),
        limit,
        ..PluginIndexQuery::default()
    }
}

async fn put(store: &CoreStore, doc: PluginIndexDoc) -> TestResult {
    store.put_plugin_index(&plugin(), &doc, NOW).await?;
    Ok(())
}

#[tokio::test]
async fn a_document_roundtrips_with_its_vector() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    let mut document = vector_doc("memory-1", "猫の予定", vec![0.5, -0.25], "bge-m3");
    document.companion_id = Some(companion("ene"));
    document.metadata_json = "{\"weight\":2}".to_owned();
    put(&store, document.clone()).await?;
    assert_eq!(
        store.get_plugin_index(&plugin(), "memory-1").await?,
        Some(document)
    );
    assert!(store.get_plugin_index(&plugin(), "ghost").await?.is_none());
    assert!(
        store
            .get_plugin_index(&PluginId::from("ene.other"), "memory-1")
            .await?
            .is_none()
    );

    put(&store, doc("memory-1", "買い物リスト")).await?;
    assert_eq!(ids_of(&store, &text_query("猫の予定", 10)).await?.len(), 0);
    assert_eq!(
        ids_of(&store, &text_query("買い物", 10)).await?,
        ["memory-1"]
    );

    store.delete_plugin_index(&plugin(), "memory-1").await?;
    store.delete_plugin_index(&plugin(), "memory-1").await?;
    assert!(
        store
            .get_plugin_index(&plugin(), "memory-1")
            .await?
            .is_none()
    );
    assert_eq!(ids_of(&store, &text_query("買い物", 10)).await?.len(), 0);

    let other = PluginId::from("ene.other");
    store
        .put_plugin_index(&plugin(), &doc("mine", "買い物"), NOW)
        .await?;
    store
        .put_plugin_index(&other, &doc("theirs", "買い物"), NOW)
        .await?;
    assert_eq!(
        store
            .search_plugin_index(&other, &text_query("買い物", 10))
            .await?
            .len(),
        1
    );
    store.erase_plugin_index(&other, true).await?;
    assert_eq!(
        ids_of(&store, &text_query("買い物", 10)).await?,
        ["mine"],
        "the other plugin's erasure left this one's rows"
    );
    Ok(())
}

#[tokio::test]
async fn japanese_queries_of_one_and_two_characters_match() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for (id, text) in [
        ("cat", "猫が好きだ"),
        ("plan", "明日の予定を確認する"),
        ("akiba", "秋葉原で買い物"),
        ("station", "東京駅で待ち合わせ"),
        ("english", "Rustで書いた記憶"),
    ] {
        put(&store, doc(id, text)).await?;
    }
    for (query, expected) in [
        ("猫", vec!["cat"]),
        ("予定", vec!["plan"]),
        ("秋葉原", vec!["akiba"]),
        ("東京", vec!["station"]),
        ("京駅", vec!["station"]),
        ("東京駅", vec!["station"]),
        ("Rust", vec!["english"]),
        ("rust", vec!["english"]),
        ("存在しない語", vec![]),
    ] {
        assert_eq!(
            found(&store, &text_query(query, 10)).await?,
            expected,
            "query {query}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_hybrid_search_ranks_a_document_both_sides_found_first() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for document in [
        vector_doc("meeting", "会議の予定", vec![1.0, 0.0], "space"),
        vector_doc("minutes", "会議の議事録", vec![0.9, 0.1], "space"),
        vector_doc("shopping", "買い物リスト", vec![0.0, 1.0], "space"),
    ] {
        put(&store, document).await?;
    }
    assert_eq!(ids_of(&store, &text_query("予定", 10)).await?, ["meeting"]);
    assert_eq!(
        ids_of(&store, &vector_query(vec![1.0, 0.0], "space", 10)).await?,
        ["meeting", "minutes"]
    );
    // A hybrid search fuses both, so the document both rank first leads.
    let hits = store
        .search_plugin_index(
            &plugin(),
            &PluginIndexQuery {
                embedding: Some(vec![1.0, 0.0]),
                embedding_space_id: Some("space".to_owned()),
                ..text_query("予定", 10)
            },
        )
        .await?;
    let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, ["meeting", "minutes"]);
    assert!(hits[0].score > hits[1].score);
    assert_eq!(hits[0].text, "会議の予定");
    assert_eq!(
        ids_of(&store, &vector_query(vec![1.0, 0.0], "other", 10))
            .await?
            .len(),
        0
    );
    assert_eq!(
        ids_of(
            &store,
            &PluginIndexQuery {
                limit: 10,
                ..PluginIndexQuery::default()
            }
        )
        .await?,
        ["meeting", "minutes", "shopping"]
    );
    Ok(())
}

#[tokio::test]
async fn searches_honour_the_companion_shared_and_data_class_filters() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    put(
        &store,
        PluginIndexDoc {
            companion_id: Some(companion("ene")),
            ..doc("ene-1", "予定を立てる")
        },
    )
    .await?;
    put(
        &store,
        PluginIndexDoc {
            companion_id: Some(companion("mio")),
            ..doc("mio-1", "予定を消す")
        },
    )
    .await?;
    put(
        &store,
        PluginIndexDoc {
            data_class: DATA_CLASS_SETTINGS.to_owned(),
            ..doc("rule", "予定の作り方")
        },
    )
    .await?;

    // Every side applies the companion filter, and `include_shared` adds the shared rows.
    assert_eq!(
        found(&store, &text_query("予定", 10)).await?,
        ["ene-1", "mio-1", "rule"]
    );
    let ene = PluginIndexQuery {
        companion_id: Some(companion("ene")),
        ..text_query("予定", 10)
    };
    assert_eq!(found(&store, &ene).await?, ["ene-1"]);
    assert_eq!(
        found(
            &store,
            &PluginIndexQuery {
                include_shared: true,
                ..ene.clone()
            }
        )
        .await?,
        ["ene-1", "rule"]
    );
    assert_eq!(
        found(
            &store,
            &PluginIndexQuery {
                companion_id: None,
                data_class: Some(DATA_CLASS_SETTINGS.to_owned()),
                ..text_query("予定", 10)
            }
        )
        .await?,
        ["rule"],
        "the data class filter keeps only one class"
    );
    Ok(())
}

#[tokio::test]
async fn a_companion_keeps_its_hits_behind_a_busier_neighbour() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    // `mio` owns sixty vectors that beat all of `ene`'s, more than the page's slack.
    for index in 0..60 {
        put(
            &store,
            PluginIndexDoc {
                companion_id: Some(companion("mio")),
                ..vector_doc(
                    &format!("mio-{index:02}"),
                    "予定",
                    vec![1.0, index as f32 / 1_000.0],
                    "space",
                )
            },
        )
        .await?;
    }
    for index in 0..3 {
        put(
            &store,
            PluginIndexDoc {
                companion_id: Some(companion("ene")),
                ..vector_doc(&format!("ene-{index}"), "予定", vec![0.4, 0.9], "space")
            },
        )
        .await?;
    }
    let query = PluginIndexQuery {
        companion_id: Some(companion("ene")),
        ..vector_query(vec![1.0, 0.0], "space", 3)
    };
    assert_eq!(
        found(&store, &query).await?,
        ["ene-0", "ene-1", "ene-2"],
        "another companion's higher scores never crowd this companion out"
    );
    assert_eq!(
        found(
            &store,
            &PluginIndexQuery {
                data_class: Some(DATA_CLASS_SETTINGS.to_owned()),
                ..query
            }
        )
        .await?
        .len(),
        0,
        "conversation vectors are not settings"
    );
    Ok(())
}

#[tokio::test]
async fn list_mode_orders_by_updated_at_then_id_and_pages_by_offset() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for (id, text, now) in [
        ("b", "二番目", "2026-01-02T00:00:00Z"),
        ("a", "同じ時刻", "2026-01-02T00:00:00Z"),
        ("c", "最も新しい", "2026-01-03T00:00:00Z"),
    ] {
        store
            .put_plugin_index(&plugin(), &doc(id, text), now)
            .await?;
    }
    let list = |limit: u32, offset: u32| PluginIndexQuery {
        limit,
        offset,
        ..PluginIndexQuery::default()
    };

    let hits = store.search_plugin_index(&plugin(), &list(10, 0)).await?;
    let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, ["c", "a", "b"]);
    assert!(hits.iter().all(|hit| hit.score == 1.0));
    assert_eq!(ids_of(&store, &list(2, 0)).await?, ["c", "a"]);
    assert_eq!(ids_of(&store, &list(2, 2)).await?, ["b"]);
    assert_eq!(ids_of(&store, &list(2, 3)).await?, Vec::<String>::new());
    assert_eq!(
        ids_of(
            &store,
            &PluginIndexQuery {
                offset: 1,
                ..text_query("最も新しい", 10)
            }
        )
        .await?,
        ["c"]
    );
    // A blank text is the whole page, never a search for nothing.
    for blank in ["", "   "] {
        let hits = store
            .search_plugin_index(
                &plugin(),
                &PluginIndexQuery {
                    text: Some(blank.to_owned()),
                    limit: 10,
                    ..PluginIndexQuery::default()
                },
            )
            .await?;
        assert_eq!(hits.len(), 3, "a blank query {blank:?} lists the documents");
        assert!(hits.iter().all(|hit| hit.score == 1.0));
    }
    Ok(())
}

#[tokio::test]
async fn a_page_paginates_past_a_hundred_hits_up_to_two_hundred_and_fifty() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    for index in 0..260 {
        put(&store, doc(&format!("memory-{index:03}"), "覚えている")).await?;
    }
    assert_eq!(
        ids_of(
            &store,
            &PluginIndexQuery {
                limit: 201,
                ..PluginIndexQuery::default()
            }
        )
        .await?
        .len(),
        201,
        "a page of 200 and a lookahead hit are returned, not clamped to 100"
    );
    assert_eq!(
        ids_of(
            &store,
            &PluginIndexQuery {
                limit: 250,
                ..PluginIndexQuery::default()
            }
        )
        .await?
        .len(),
        250
    );
    assert_eq!(
        ids_of(&store, &text_query("覚えている", 250)).await?.len(),
        250
    );
    Ok(())
}

#[tokio::test]
async fn erasing_a_plugin_index_keeps_settings_until_asked_for_them() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    put(&store, vector_doc("memory", "予定", vec![1.0], "space")).await?;
    put(
        &store,
        PluginIndexDoc {
            data_class: DATA_CLASS_SETTINGS.to_owned(),
            ..doc("rule", "設定")
        },
    )
    .await?;
    let by_vector = vector_query(vec![1.0], "space", 10);

    assert_eq!(ids_of(&store, &by_vector).await?, ["memory"]);
    store.erase_plugin_index(&plugin(), false).await?;
    assert!(store.get_plugin_index(&plugin(), "memory").await?.is_none());
    assert!(store.get_plugin_index(&plugin(), "rule").await?.is_some());
    assert_eq!(ids_of(&store, &by_vector).await?.len(), 0);

    store.erase_plugin_index(&plugin(), true).await?;
    assert!(store.get_plugin_index(&plugin(), "rule").await?.is_none());
    assert_eq!(ids_of(&store, &text_query("設定", 10)).await?.len(), 0);
    Ok(())
}
