//! What recall and search find, and what the index asks a provider for.

use super::{
    insert,
    recall::{find, recall},
    vectors::{Meaning, fill, index},
};
use crate::{
    model::Model,
    store,
    testing::{TestActor, answers, column, connection_to, provider, selection, serve},
};
use anyhow::Result;
use axum::{Json, Router, http::StatusCode, routing::post};
use ene_rpc::{self as w, model_selection::Role};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::task::AbortOnDropHandle;

/// A server whose embeddings are what `embed` makes of a text; a batch with one
/// it has none for is refused whole.
struct Provider {
    endpoint: String,
    /// The texts it was asked for, one entry for each request.
    asked: Arc<Mutex<Vec<Vec<String>>>>,
    /// Held for writing, it keeps every answer back.
    answering: Arc<RwLock<()>>,
    _serving: AbortOnDropHandle<std::io::Result<()>>,
}

impl Provider {
    async fn start<F>(embed: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<Vec<f64>> + Clone + Send + Sync + 'static,
    {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let answering = Arc::new(RwLock::new(()));
        let (heard, allowed) = (Arc::clone(&asked), Arc::clone(&answering));
        let answer = move |Json(request): Json<Value>| {
            let texts: Vec<String> = serde_json::from_value(request["input"].clone()).unwrap();
            let vectors: Option<Vec<_>> = texts.iter().map(|text| embed(text)).collect();
            heard.lock().push(texts);
            let answer = vectors.map(|vectors| {
                let data: Vec<_> = vectors
                    .iter()
                    .enumerate()
                    .map(|(index, vector)| {
                        json!({"object":"embedding","index":index,"embedding":vector})
                    })
                    .collect();
                Json(json!({
                    "object": "list",
                    "data": data,
                    "model": "fixture",
                    "usage": {"prompt_tokens": 1, "total_tokens": 1},
                }))
            });
            let allowed = Arc::clone(&allowed);
            async move {
                let _allowed = allowed.read().await;
                answer.ok_or(StatusCode::BAD_REQUEST)
            }
        };
        let (serving, base) = serve(Router::new().route("/v1/embeddings", post(answer))).await?;
        Ok(Self {
            endpoint: format!("{base}/v1"),
            asked,
            answering,
            _serving: serving,
        })
    }

    /// The texts asked for since the last look.
    fn texts(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock()).concat()
    }
}

/// Puts what is said about drinks on one axis and the rest on another, so a
/// paraphrase and a question share a direction without sharing a word.
fn by_topic(text: &str) -> Option<Vec<f64>> {
    let drinks = text.contains("紅茶") || text.contains("飲み物");
    Some(if drinks {
        vec![1.0, 0.0]
    } else {
        vec![0.0, 1.0]
    })
}

struct Store(TestActor);

impl Store {
    async fn open() -> Result<Self> {
        Ok(Self(TestActor::new().await?))
    }

    async fn remember(&self, id: &str, text: &str, importance: u32) -> Result<()> {
        self.remember_for("ene", id, text, importance, false).await
    }

    async fn remember_for(
        &self,
        companion: &str,
        id: &str,
        text: &str,
        importance: u32,
        shared: bool,
    ) -> Result<()> {
        let memory = w::Memory {
            id: id.into(),
            companion_id: companion.into(),
            revision: 1,
            shared,
            text: text.into(),
            importance,
            ..Default::default()
        };
        insert(&mut *self.0.db.acquire().await?, &memory, None).await
    }

    /// Gives the host the embedding model `endpoint` serves, and answers it.
    async fn assign_embedding(&self, endpoint: &str) -> Result<Model> {
        let selection = selection(Role::Embedding, "embedding", "fixture");
        let connection = connection_to("embedding", provider("openai-compatible", endpoint));
        let mut assignments = store::assignments(&mut *self.0.db.acquire().await?).await?;
        assignments
            .models
            .retain(|model| model.role != Role::Embedding);
        assignments.models.push(selection.clone());
        store::save_setting(&self.0.db, &mut assignments).await?;
        store::put(&mut *self.0.db.acquire().await?, "embedding", &connection).await?;
        self.0.host.models.model(selection, connection).await
    }

    async fn index(&self, model: &Model) -> Result<()> {
        index(&self.0.db, model, 256).await
    }

    async fn search(&self, question: &str) -> Result<Vec<String>> {
        self.search_for("ene", question).await
    }

    async fn search_for(&self, companion: &str, question: &str) -> Result<Vec<String>> {
        let request = w::MemoryQuery {
            companion_id: companion.into(),
            query: question.into(),
            limit: 10,
            ..Default::default()
        };
        Ok(ids(find(&self.0.db, &self.0.host.models, &request)
            .await?
            .items))
    }

    async fn recall(&self, question: &str, meaning: Option<&Meaning>) -> Result<Vec<String>> {
        Ok(ids(recall(&self.0.db, "ene", question, meaning).await?))
    }
}

const NOTHING: [&str; 0] = [];

fn ids(memories: Vec<w::Memory>) -> Vec<String> {
    memories.into_iter().map(|memory| memory.id).collect()
}

#[tokio::test]
async fn pinned_memories_come_first_while_their_characters_fit() -> Result<()> {
    let store = Store::open().await?;
    // Each one was last used later than the one before it.
    for used in 0..4 {
        let id = format!("pinned-{used}");
        store.remember(&id, &"あ".repeat(1000), 10).await?;
        sqlx::query("UPDATE memories SET last_used=?1,updated_at=?1 WHERE id=?2")
            .bind(used)
            .bind(id)
            .execute(&store.0.db)
            .await?;
    }
    store.remember("tea", "紅茶が好き", 5).await?;
    assert_eq!(
        store.recall("紅茶が好き", None).await?,
        ["pinned-3", "pinned-2", "pinned-1", "tea"],
        "a character costs the same in every script"
    );
    // One that does not fit is recalled like any other, when it answers.
    let recalled = store.recall("あああ", None).await?;
    assert_eq!(recalled, ["pinned-3", "pinned-2", "pinned-1", "pinned-0"]);
    Ok(())
}

#[tokio::test]
async fn a_search_finds_a_paraphrase_the_words_miss() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    store.assign_embedding(&provider.endpoint).await?;
    store.remember("tea", "紅茶が好き", 6).await?;
    store.remember("drinks", "温かい飲み物が好み", 6).await?;
    store.remember("work", "仕事は火曜に始まる", 6).await?;
    assert_eq!(store.search("紅茶").await?, ["tea", "drinks", "work"]);
    // Without an answer from the provider, the words still find theirs.
    let failing = Provider::start(|_| None).await?;
    store.assign_embedding(&failing.endpoint).await?;
    assert_eq!(store.search("紅茶").await?, ["tea"]);
    Ok(())
}

#[tokio::test]
async fn a_search_finds_what_a_turn_no_longer_recalls() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("forgotten", "温かい飲み物が好み", 1).await?;
    assert_eq!(store.search("紅茶").await?, ["forgotten"]);
    let meaning = Meaning::of(&store.0.db, &model, "紅茶").await?;
    assert_eq!(store.recall("紅茶", Some(&meaning)).await?, NOTHING);
    Ok(())
}

#[tokio::test]
async fn a_turn_compares_only_what_is_indexed() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("drinks", "温かい飲み物が好み", 6).await?;
    let meaning = Meaning::of(&store.0.db, &model, "紅茶").await?;
    assert_eq!(store.recall("紅茶", Some(&meaning)).await?, NOTHING);
    assert_eq!(
        provider.texts(),
        ["紅茶"],
        "a turn never waits for the index"
    );
    store.index(&model).await?;
    assert_eq!(store.recall("紅茶", Some(&meaning)).await?, ["drinks"]);
    Ok(())
}

#[tokio::test]
async fn only_what_a_vector_means_makes_it_be_asked_for_again() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    let mut model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("tea", "紅茶が好き", 6).await?;
    store.index(&model).await?;
    assert_eq!(provider.texts(), ["紅茶が好き"]);
    model.provider.settings = answers(&[("api", "responses")]);
    store.index(&model).await?;
    assert!(
        provider.texts().is_empty(),
        "how it is reached says nothing"
    );
    model.selection.model = "another-model".into();
    store.index(&model).await?;
    assert_eq!(provider.texts(), ["紅茶が好き"]);
    model.settings.dimensions = Some(2);
    store.index(&model).await?;
    assert_eq!(provider.texts(), ["紅茶が好き"]);
    Ok(())
}

#[tokio::test]
async fn vectors_of_a_width_no_longer_answered_are_made_again() -> Result<()> {
    let store = Store::open().await?;
    let width = Arc::new(Mutex::new(2));
    let answered = Arc::clone(&width);
    let provider = Provider::start(move |_| Some(vec![1.0; *answered.lock()])).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("tea", "紅茶が好き", 6).await?;
    store.index(&model).await?;
    *width.lock() = 3;
    let meaning = Meaning::of(&store.0.db, &model, "drinks").await?;
    assert_eq!(store.recall("drinks", Some(&meaning)).await?, NOTHING);
    store.index(&model).await?;
    assert_eq!(store.recall("drinks", Some(&meaning)).await?, ["tea"]);
    Ok(())
}

#[tokio::test]
async fn a_memory_the_provider_refuses_holds_back_no_other() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(|text| by_topic(text).filter(|_| text != "refused")).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("refused", "refused", 6).await?;
    store.remember("drinks", "温かい飲み物が好み", 6).await?;
    store.index(&model).await?;
    let meaning = Meaning::of(&store.0.db, &model, "紅茶").await?;
    assert_eq!(store.recall("紅茶", Some(&meaning)).await?, ["drinks"]);
    Ok(())
}

#[tokio::test]
async fn a_vector_that_comes_after_its_memory_was_erased_is_not_kept() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("tea", "紅茶が好き", 6).await?;
    let held = provider.answering.write().await;
    let erase = async {
        while provider.asked.lock().is_empty() {
            tokio::task::yield_now().await;
        }
        sqlx::query("DELETE FROM memories")
            .execute(&store.0.db)
            .await?;
        drop(held);
        anyhow::Ok(())
    };
    tokio::try_join!(store.index(&model), erase)?;
    assert_eq!(
        column::<i64>(&store.0.db, "SELECT count(*) FROM memory_embeddings").await?,
        [0]
    );
    Ok(())
}

#[tokio::test]
async fn the_index_reaches_memories_older_than_a_comparison_does() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    let model = store.assign_embedding(&provider.endpoint).await?;
    store.remember("newer", "仕事は火曜に始まる", 6).await?;
    store.index(&model).await?;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2000)
         INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used)
         SELECT 'n'||i,'ene',0,1,'tea',6,'',unixepoch()+10,unixepoch()+10 FROM n",
    )
    .execute(&store.0.db)
    .await?;
    sqlx::query(
        "INSERT INTO memory_embeddings(space,memory_id,vector)
         SELECT e.space,m.id,e.vector FROM memories m, memory_embeddings e WHERE m.id<>'newer'",
    )
    .execute(&store.0.db)
    .await?;
    store.remember("oldest", "紅茶が好き", 6).await?;
    provider.texts();
    store.index(&model).await?;
    assert_eq!(provider.texts(), ["紅茶が好き"]);
    Ok(())
}

/// There is one index for the memories: a fact two companions share is embedded
/// once, and both find it.
#[tokio::test]
async fn a_shared_memory_is_embedded_once() -> Result<()> {
    let store = Store::open().await?;
    let provider = Provider::start(by_topic).await?;
    store.assign_embedding(&provider.endpoint).await?;
    store
        .remember_for("ene", "tea", "紅茶が好き", 6, true)
        .await?;
    store
        .remember_for("ken", "work", "仕事は火曜に始まる", 6, false)
        .await?;
    fill(&store.0.host.models, &store.0.db).await?;
    let mut asked = provider.texts();
    asked.sort();
    assert_eq!(
        asked,
        ["仕事は火曜に始まる", "紅茶が好き"],
        "each memory is embedded once, whoever keeps it"
    );
    fill(&store.0.host.models, &store.0.db).await?;
    assert!(
        provider.texts().is_empty(),
        "what is indexed is not asked for again"
    );
    assert_eq!(
        store
            .search_for("ken", "紅茶")
            .await?
            .first()
            .map(String::as_str),
        Some("tea"),
        "a shared memory is the other companion's too"
    );
    assert_eq!(store.search_for("ene", "紅茶").await?, ["tea"]);
    Ok(())
}
