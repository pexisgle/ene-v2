//! How long a language model's context is, and where the host learned it.
//!
//! No provider is obliged to publish its models' context windows, so the host
//! takes them in the order most likely to be right: the number the person set
//! on the assignment, then what the server itself reports, then the catalog,
//! then a default small enough to be safe. A server that says nothing only
//! costs the steps after it.
//!
//! The server is asked in the shapes the servers that report a window use:
//!
//! - its OpenAI `/models` list, for OpenRouter's `context_length`, vLLM's
//!   `max_model_len`, LM Studio's `loaded_context_length` (which wins over the
//!   model's maximum) and a gateway's `context_window` or
//!   `top_provider.context_length`, in one request per connection;
//! - llama.cpp's `/props`, whose `default_generation_settings.n_ctx` is the
//!   context it was started with;
//! - Ollama's `/api/show`, whose `num_ctx` parameter is the context the model
//!   was loaded with and wins over the largest one its `model_info` declares.
//!
//! Ollama is recognised by the port it opens by default (11434) or by
//! answering `/api/version`; every other server is asked for its properties
//! first. Each request carries the connection's credential through the same
//! transport the model's own requests use, is bounded in size and time, and
//! nothing it answers is logged.

use super::{adapters::AdapterKind, catalog::vendor};
use ene_rpc::Connection;
use rig_core::http_client::DynHttpClient;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

/// The window a language model is assumed to have when nothing knows it: what
/// a modest model reads, rather than a number that would refuse a prompt.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u32 = 16_000;

/// A window outside this range is not a model's: below it no prompt fits, and
/// above it no model goes.
const WINDOW_RANGE: std::ops::RangeInclusive<u32> = 1_024..=10_000_000;

/// How long a server's answer is kept, per connection and revision.
const KEPT: Duration = Duration::from_secs(6 * 60 * 60);

/// How long the host waits for a server to say what one model's context is,
/// across every shape it asks in.
const BUDGET: Duration = Duration::from_secs(5);

/// The most of a server's answer the host reads.
const BODY_LIMIT: usize = 512 * 1024;

/// The port Ollama opens when nothing says otherwise.
const OLLAMA_PORT: u16 = 11_434;

/// Where a context window came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Source {
    /// The number the person set on the assignment.
    Manual,
    /// The connection's own server reported it.
    Endpoint,
    /// The model catalog, models.dev, knows it.
    Catalog,
    /// The definition of a model the host runs itself.
    Definition,
    /// Nothing knew it, so [`DEFAULT_CONTEXT_WINDOW`] stands.
    #[default]
    Default,
}

impl Source {
    /// The name a trace spells it with.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Endpoint => "endpoint",
            Self::Catalog => "models.dev",
            Self::Definition => "definition",
            Self::Default => "default",
        }
    }

    /// The source the contract carries to the client.
    pub(crate) fn rpc(self) -> ene_rpc::ContextSource {
        match self {
            Self::Manual => ene_rpc::ContextSource::Manual,
            Self::Endpoint => ene_rpc::ContextSource::Endpoint,
            Self::Catalog => ene_rpc::ContextSource::Catalog,
            Self::Definition => ene_rpc::ContextSource::Definition,
            Self::Default => ene_rpc::ContextSource::Default,
        }
    }
}

/// A context window and where the host learned it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) tokens: u32,
    pub(crate) source: Source,
}

/// The window a model reached on an outside server is used with, first known
/// wins: the person's number, the server's, the catalog's, then the default.
pub(crate) fn resolve(
    manual: Option<u32>,
    endpoint: Option<u32>,
    catalog: Option<u32>,
) -> Resolved {
    if let Some(tokens) = manual {
        return Resolved {
            tokens,
            source: Source::Manual,
        };
    }
    if let Some(tokens) = endpoint {
        return Resolved {
            tokens,
            source: Source::Endpoint,
        };
    }
    if let Some(tokens) = catalog {
        return Resolved {
            tokens,
            source: Source::Catalog,
        };
    }
    Resolved {
        tokens: DEFAULT_CONTEXT_WINDOW,
        source: Source::Default,
    }
}

/// The window a model the host runs itself is used with: the person's number
/// when they set one, else the one its definition gives.
pub(crate) fn defined(manual: Option<u32>, declared: u32) -> Resolved {
    match manual {
        Some(tokens) => Resolved {
            tokens,
            source: Source::Manual,
        },
        None => Resolved {
            tokens: declared,
            source: Source::Definition,
        },
    }
}

/// Whether asking `connection`'s server can say anything: an OpenAI-compatible
/// server on a host no vendor maps. A known vendor's catalog row is already
/// what the server would report.
fn askable(connection: &Connection) -> bool {
    AdapterKind::parse(&connection.adapter) == Some(AdapterKind::Compatible)
        && vendor(connection).is_none()
}

/// One connection's server, asked about the models it serves.
#[derive(Clone, Copy)]
pub(crate) struct Sizing<'a> {
    connection: &'a Connection,
    /// The base URL the model is reached on, such as `…/v1`.
    base: &'a str,
    http: &'a DynHttpClient,
    cache: &'a EndpointWindows,
}

impl<'a> Sizing<'a> {
    pub(crate) const fn new(
        connection: &'a Connection,
        base: &'a str,
        http: &'a DynHttpClient,
        cache: &'a EndpointWindows,
    ) -> Self {
        Self {
            connection,
            base,
            http,
            cache,
        }
    }

    /// The window this connection's server reports for `model`, from the cache
    /// when it was already asked; `None` when it is not a server the host
    /// asks, or when it does not say.
    pub(crate) async fn endpoint(&self, model: &str) -> Option<u32> {
        if !askable(self.connection) {
            return None;
        }
        self.cache.window(self, model).await
    }

    /// The root the server's own endpoints live under: a versioned base such
    /// as `…/v1` keeps its origin and drops the version.
    fn root(&self) -> &str {
        self.base.strip_suffix("/v1").unwrap_or(self.base)
    }

    /// What the server says about the one model, for a server whose list names
    /// only the models it serves.
    async fn ask(&self, model: &str) -> Option<u32> {
        let root = self.root();
        if self.port() == Some(OLLAMA_PORT) {
            return self.ollama(root, model).await;
        }
        if let Some(body) = self.get(format!("{root}/props")).await
            && let Some(window) = props_window(&body)
        {
            return Some(window);
        }
        self.ollama(root, model).await
    }

    /// Ollama describes each model it holds: the context it loaded it with and
    /// the largest one the model declares.
    async fn ollama(&self, root: &str, model: &str) -> Option<u32> {
        // An Ollama server answers its version; a llama.cpp one does not.
        self.get(format!("{root}/api/version")).await?;
        let body = serde_json::json!({ "model": model }).to_string();
        let answer = self.post(format!("{root}/api/show"), body).await?;
        ollama_window(&answer)
    }

    /// The port the model is reached on, when the base names one.
    fn port(&self) -> Option<u16> {
        url::Url::parse(self.base)
            .ok()
            .and_then(|url| url.port_or_known_default())
    }

    async fn get(&self, url: String) -> Option<Vec<u8>> {
        let request = http::Request::get(url).body(bytes::Bytes::new()).ok()?;
        self.answer(request).await
    }

    async fn post(&self, url: String, body: String) -> Option<Vec<u8>> {
        let request = http::Request::post(url)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(bytes::Bytes::from(body))
            .ok()?;
        self.answer(request).await
    }

    /// The body of an answer within the size the host reads; `None` when the
    /// server refused, failed or said nothing. How long the host waits is the
    /// probe's budget, not this one request's.
    async fn answer(&self, request: http::Request<bytes::Bytes>) -> Option<Vec<u8>> {
        use rig_core::http_client::HttpClientExt as _;
        let response = self.http.send_streaming(request).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        super::read_stream(response, BODY_LIMIT).await.ok()
    }
}

/// What the servers of the connections the host sized said, so one build asks
/// once and one listing asks for its whole list in one request.
#[derive(Clone, Debug, Default)]
pub(crate) struct EndpointWindows(Arc<parking_lot::Mutex<HashMap<Key, Answer>>>);

/// A connection and the revision it was asked at.
type Key = (String, i64);

/// What one server said, and when it said it.
#[derive(Clone, Debug)]
struct Answer {
    at: Instant,
    /// What its `/models` listed, by model id; `None` until it was asked.
    listed: Option<HashMap<String, u32>>,
    /// What it said about one model, by id, when its list alone did not say.
    asked: HashMap<String, Option<u32>>,
}

impl Default for Answer {
    fn default() -> Self {
        Self {
            at: Instant::now(),
            listed: None,
            asked: HashMap::new(),
        }
    }
}

impl EndpointWindows {
    /// The window `sizing`'s server reports for `model`, asking it once per
    /// lifetime of an answer.
    async fn window(&self, sizing: &Sizing<'_>, model: &str) -> Option<u32> {
        let key = (sizing.connection.id.clone(), sizing.connection.revision);
        if let Some(settled) = self.settled(&key, model) {
            return settled;
        }
        // One model is worth a few seconds, not a timeout per shape it may be
        // listed in.
        let probe = async {
            if !self.listed(&key) {
                // One request answers for every model the server lists.
                let listed = match sizing.get(format!("{}/models", sizing.base)).await {
                    Some(body) => listed_windows(&body),
                    None => HashMap::new(),
                };
                self.remember(&key, |answer| answer.listed = Some(listed));
                if let Some(settled) = self.settled(&key, model) {
                    return settled;
                }
            }
            // Its list does not say, so ask it about the one model.
            let window = sizing.ask(model).await;
            self.remember(&key, |answer| {
                answer.asked.insert(model.to_owned(), window);
            });
            window
        };
        match tokio::time::timeout(BUDGET, probe).await {
            Ok(window) => window,
            Err(_) => {
                // A server that did not answer in time is not asked about this
                // model again until the answer expires.
                self.remember(&key, |answer| {
                    let model = model.to_owned();
                    answer.asked.entry(model).or_insert(None);
                });
                None
            }
        }
    }

    /// What the answer settled for `model` without asking the server again:
    /// `None` while it still has to be asked, `Some(None)` when it was asked
    /// and said nothing.
    fn settled(&self, key: &Key, model: &str) -> Option<Option<u32>> {
        self.with(key, |answer| {
            answer
                .listed
                .as_ref()
                .and_then(|listed| lookup(listed, model))
                .map(Some)
                .or_else(|| answer.asked.get(model).copied())
        })
        .flatten()
    }

    /// Whether the server's list was already read.
    fn listed(&self, key: &Key) -> bool {
        self.with(key, |answer| answer.listed.is_some())
            .unwrap_or(false)
    }

    /// Reads the answer `key` still has, when it is not too old to trust.
    fn with<T>(&self, key: &Key, read: impl FnOnce(&Answer) -> T) -> Option<T> {
        let answers = self.0.lock();
        answers
            .get(key)
            .filter(|answer| answer.at.elapsed() < KEPT)
            .map(read)
    }

    /// Keeps what the server said, starting a fresh answer when the old one is
    /// too old to add to.
    fn remember(&self, key: &Key, update: impl FnOnce(&mut Answer)) {
        let mut answers = self.0.lock();
        if answers
            .get(key)
            .is_none_or(|answer| answer.at.elapsed() >= KEPT)
        {
            answers.insert(key.clone(), Answer::default());
        }
        if let Some(answer) = answers.get_mut(key) {
            update(answer);
        }
    }
}

/// The windows an OpenAI-style `/models` answer lists, by model id.
fn listed_windows(body: &[u8]) -> HashMap<String, u32> {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return HashMap::new();
    };
    let Some(entries) = json.get("data").and_then(serde_json::Value::as_array) else {
        return HashMap::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(serde_json::Value::as_str)?;
            Some((id.to_owned(), entry_window(entry)?))
        })
        .collect()
}

/// The window one listed model reports, under whichever of the names its
/// server uses: LM Studio's loaded length wins over the model's maximum,
/// because that is what the running server holds.
fn entry_window(entry: &serde_json::Value) -> Option<u32> {
    const KEYS: [&str; 5] = [
        "loaded_context_length",
        "context_length",
        "max_model_len",
        "context_window",
        "max_context_length",
    ];
    KEYS.iter()
        .find_map(|key| tokens(entry.get(*key)?))
        .or_else(|| tokens(entry.get("top_provider")?.get("context_length")?))
}

/// The context llama.cpp reports: what it loaded the model with, else what it
/// was started with.
fn props_window(body: &[u8]) -> Option<u32> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    json.get("default_generation_settings")
        .and_then(|settings| settings.get("n_ctx"))
        .and_then(tokens)
        .or_else(|| json.get("n_ctx").and_then(tokens))
}

/// The context Ollama reports for a model: the `num_ctx` it loaded the model
/// with wins over the largest context the model itself declares.
fn ollama_window(body: &[u8]) -> Option<u32> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    json.get("parameters")
        .and_then(serde_json::Value::as_str)
        .and_then(num_ctx)
        .or_else(|| {
            json.get("model_info")
                .and_then(serde_json::Value::as_object)
                .and_then(|info| {
                    info.iter()
                        .filter(|(key, _)| key.ends_with(".context_length"))
                        .filter_map(|(_, value)| tokens(value))
                        .max()
                })
        })
}

/// The `num_ctx` line of the parameters Ollama loaded a model with.
fn num_ctx(parameters: &str) -> Option<u32> {
    parameters.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next()) {
            (Some("num_ctx"), Some(value)) => value
                .parse::<u32>()
                .ok()
                .filter(|count| WINDOW_RANGE.contains(count)),
            _ => None,
        }
    })
}

/// A token count a server reported, when it is one a model could have.
fn tokens(value: &serde_json::Value) -> Option<u32> {
    let count = match value {
        serde_json::Value::String(text) => text.parse::<u64>().ok()?,
        value => value.as_u64()?,
    };
    let count = u32::try_from(count).ok()?;
    WINDOW_RANGE.contains(&count).then_some(count)
}

/// The window a server's list holds for `model`: its id as given, or the same
/// id in another case.
fn lookup(listed: &HashMap<String, u32>, model: &str) -> Option<u32> {
    listed.get(model).copied().or_else(|| {
        listed
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(model))
            .map(|(_, window)| *window)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_source_that_knows_a_window_wins() {
        let resolved = resolve(Some(200_000), Some(128_000), Some(64_000));
        assert_eq!(
            resolved,
            Resolved {
                tokens: 200_000,
                source: Source::Manual
            }
        );
        assert_eq!(
            resolve(None, Some(128_000), Some(64_000)).source,
            Source::Endpoint
        );
        assert_eq!(resolve(None, None, Some(64_000)).source, Source::Catalog);
        assert_eq!(
            resolve(None, None, None),
            Resolved {
                tokens: DEFAULT_CONTEXT_WINDOW,
                source: Source::Default
            }
        );
        // A model the host runs itself is sized by its definition, unless the
        // person says otherwise.
        assert_eq!(defined(None, 8_192).tokens, 8_192);
        assert_eq!(defined(None, 8_192).source, Source::Definition);
        assert_eq!(defined(Some(32_768), 8_192).tokens, 32_768);
        assert_eq!(defined(Some(32_768), 8_192).source, Source::Manual);
    }

    /// The model list of an OpenRouter gateway, a vLLM server and LM Studio.
    #[test]
    fn every_listed_shape_names_the_window_of_its_model() {
        // OpenRouter puts the window on the model and on its top provider.
        let openrouter = br#"{"data":[
            {"id":"deepseek/deepseek-v4.1-flash-1017","context_length":163840,
             "top_provider":{"context_length":131072},"max_completion_tokens":8192}
        ]}"#;
        assert_eq!(
            lookup(
                &listed_windows(openrouter),
                "deepseek/deepseek-v4.1-flash-1017"
            ),
            Some(163_840)
        );
        // A gateway without the per-model field still names it per provider.
        let provider = br#"{"data":[
            {"id":"flash","top_provider":{"context_length":65536}}
        ]}"#;
        assert_eq!(lookup(&listed_windows(provider), "flash"), Some(65_536));
        // vLLM reports what the engine was started with.
        let vllm = br#"{"object":"list","data":[
            {"id":"Qwen/Qwen3-32B","object":"model","max_model_len":32768}
        ]}"#;
        assert_eq!(
            lookup(&listed_windows(vllm), "Qwen/Qwen3-32B"),
            Some(32_768)
        );
        // A gateway that calls it a context window.
        let gateway = br#"{"data":[{"id":"work-model","context_window":1000000}]}"#;
        assert_eq!(
            lookup(&listed_windows(gateway), "work-model"),
            Some(1_000_000)
        );
        // LM Studio reports both the model's maximum and what it loaded; the
        // loaded one is what a request is measured against.
        let lm_studio = br#"{"data":[
            {"id":"qwen3-8b","max_context_length":131072,"loaded_context_length":8192}
        ]}"#;
        assert_eq!(lookup(&listed_windows(lm_studio), "qwen3-8b"), Some(8_192));
        // A server that names no window says nothing, and a nonsense one is
        // not a window either.
        assert!(
            lookup(
                &listed_windows(br#"{"data":[{"id":"unknown","max_completion_tokens":8192}]}"#),
                "unknown"
            )
            .is_none()
        );
        assert!(
            lookup(
                &listed_windows(br#"{"data":[{"id":"tiny","context_length":16}]}"#),
                "tiny"
            )
            .is_none()
        );
        assert!(listed_windows(b"not json").is_empty());
        // A model id the server spells in another case is still its own.
        assert_eq!(
            lookup(&listed_windows(gateway), "WORK-MODEL"),
            Some(1_000_000)
        );
    }

    #[test]
    fn llama_cpp_reports_the_context_it_loaded() {
        let loaded =
            br#"{"default_generation_settings":{"n_ctx":16384,"params":{}},"n_ctx":16384}"#;
        assert_eq!(props_window(loaded), Some(16_384));
        let bare = br#"{"n_ctx":4096}"#;
        assert_eq!(props_window(bare), Some(4_096));
        assert_eq!(props_window(br#"{"default_generation_settings":{}}"#), None);
        assert_eq!(props_window(b"/props is not json"), None);
    }

    #[test]
    fn ollama_prefers_the_num_ctx_it_loaded_over_the_models_maximum() {
        let loaded = br#"{
            "model_info":{"llama.context_length":131072,"llama.rope.freq_base":10000.0},
            "parameters":"num_keep 24\nnum_ctx 8192\nstop \"<|start|>\"",
            "template":"..."
        }"#;
        assert_eq!(ollama_window(loaded), Some(8_192));
        // Without a loaded context the model's own declared length stands.
        let declared = br#"{"model_info":{"gemma3.context_length":32768},"parameters":""}"#;
        assert_eq!(ollama_window(declared), Some(32_768));
        assert_eq!(ollama_window(br#"{"model_info":{},"parameters":""}"#), None);
        assert_eq!(ollama_window(b"<html>not found</html>"), None);
    }

    /// A server asking for an Ollama-shaped answer is never given one: only
    /// the shapes it sends are read.
    #[test]
    fn an_answer_of_the_wrong_shape_says_nothing() {
        let props = br#"{"default_generation_settings":{"n_ctx":8192}}"#;
        assert_eq!(props_window(props), Some(8_192));
        assert_eq!(ollama_window(props), None);
        let show = br#"{"model_info":{"llama.context_length":4096},"parameters":"num_ctx 2048"}"#;
        assert_eq!(ollama_window(show), Some(2_048));
        assert_eq!(props_window(show), None);
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stub server, reached on loopback, and the requests it answered.
    async fn serve(router: axum::Router) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _served: std::io::Result<()> = axum::serve(listener, router).await;
        });
        Ok((base, server))
    }

    /// A connection to the model's base URL, as a person configured it.
    fn connection(adapter: &str, endpoint: &str) -> Connection {
        Connection {
            id: "compatible".into(),
            revision: 1,
            adapter: adapter.into(),
            endpoint: endpoint.into(),
            ..Default::default()
        }
    }

    /// The client a model's own requests travel on: the same transport, with
    /// no credential to attach.
    fn http(connection: &Connection) -> anyhow::Result<DynHttpClient> {
        let endpoint = url::Url::parse(&connection.endpoint)?;
        Ok(DynHttpClient::new(
            super::super::transport::ConnectionHttp::new(
                connection,
                &endpoint,
                None,
                crate::net::client_builder().build()?,
            )?,
        ))
    }

    /// An OpenAI-compatible gateway names the window in its model list, and one
    /// request per connection answers for every model in it.
    #[tokio::test]
    async fn one_list_request_sizes_every_model_the_server_lists() -> anyhow::Result<()> {
        let lists = Arc::new(AtomicUsize::new(0));
        let counter = lists.clone();
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"data":[
                        {"id":"work-model","context_length":128000},
                        {"id":"small-model","max_model_len":8192},
                        {"id":"silent-model"}
                    ]}))
                }
            }),
        );
        let (base, server) = serve(router).await?;
        let endpoint = format!("{base}/v1");
        let connection = connection("openai-compatible", &endpoint);
        let http = http(&connection)?;
        let cache = EndpointWindows::default();
        let sizing = Sizing::new(&connection, &endpoint, &http, &cache);
        assert_eq!(sizing.endpoint("work-model").await, Some(128_000));
        assert_eq!(sizing.endpoint("small-model").await, Some(8_192));
        assert_eq!(sizing.endpoint("silent-model").await, None);
        assert_eq!(sizing.endpoint("work-model").await, Some(128_000));
        assert_eq!(lists.load(Ordering::SeqCst), 1);
        // A server whose list says nothing is asked about the model itself,
        // and the answer is kept too.
        assert_eq!(sizing.endpoint("silent-model").await, None);
        assert_eq!(lists.load(Ordering::SeqCst), 1);
        server.abort();
        Ok(())
    }

    /// llama.cpp's list names the models it serves without a window; its
    /// properties say the context it was started with.
    #[tokio::test]
    async fn llama_cpps_properties_size_a_model_its_list_does_not() -> anyhow::Result<()> {
        let router = axum::Router::new()
            .route(
                "/v1/models",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"data":[{"id":"local"}]}))
                }),
            )
            .route(
                "/props",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "default_generation_settings":{"n_ctx":32768},"n_ctx":32768
                    }))
                }),
            );
        let (base, server) = serve(router).await?;
        let endpoint = format!("{base}/v1");
        let connection = connection("openai-compatible", &endpoint);
        let http = http(&connection)?;
        let cache = EndpointWindows::default();
        let sizing = Sizing::new(&connection, &endpoint, &http, &cache);
        assert_eq!(sizing.endpoint("local").await, Some(32_768));
        server.abort();
        Ok(())
    }

    /// An Ollama server is recognised by answering its version, and describes
    /// the context each model was loaded with.
    #[tokio::test]
    async fn ollama_is_recognised_by_its_version_and_describes_its_model() -> anyhow::Result<()> {
        let router = axum::Router::new()
            .route(
                "/v1/models",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({"data":[{"id":"llama3"}]}))
                }),
            )
            .route(
                "/api/version",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"version":"0.9.0"})) }),
            )
            .route(
                "/api/show",
                axum::routing::post(|body: axum::Json<serde_json::Value>| async move {
                    assert_eq!(body.0["model"], "llama3");
                    axum::Json(serde_json::json!({
                        "model_info":{"llama.context_length":131072},
                        "parameters":"num_ctx 16384"
                    }))
                }),
            );
        let (base, server) = serve(router).await?;
        let endpoint = format!("{base}/v1");
        let connection = connection("openai-compatible", &endpoint);
        let http = http(&connection)?;
        let cache = EndpointWindows::default();
        let sizing = Sizing::new(&connection, &endpoint, &http, &cache);
        // The loaded context wins over the largest the model declares.
        assert_eq!(sizing.endpoint("llama3").await, Some(16_384));
        server.abort();
        Ok(())
    }

    /// A provider the catalog knows by name is never asked: its row is what
    /// the server would say, and asking would spend a request to learn less.
    #[tokio::test]
    async fn a_known_vendor_is_not_asked() -> anyhow::Result<()> {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let router = axum::Router::new().route(
            "/models",
            axum::routing::get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({"data":[]}))
                }
            }),
        );
        let (base, server) = serve(router).await?;
        let connection = connection("openrouter", &format!("{base}/models"));
        let http = http(&connection)?;
        let cache = EndpointWindows::default();
        let sizing = Sizing::new(&connection, &connection.endpoint, &http, &cache);
        assert_eq!(sizing.endpoint("work-model").await, None);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        server.abort();
        Ok(())
    }
}
