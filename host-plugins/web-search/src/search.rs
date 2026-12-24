//! The search itself: per-provider request building, response parsing and the
//! result JSON shape, behind a guarded HTTP client.

use std::time::Duration;

use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Mutex, time::Instant};

use crate::config::{Config, Provider};

const INVALID_ARGUMENTS: &str = "invalid web_search arguments";
const INVALID_QUERY: &str = "invalid search query";
const REQUEST_FAILED: &str = "search request failed";
const RESPONSE_TOO_LARGE: &str = "search response too large";
const INVALID_RESPONSE: &str = "the search provider returned an invalid response";
const USER_AGENT: &str = concat!("ene-web-search/", env!("CARGO_PKG_VERSION"));
const MAX_BODY: usize = 512 * 1024;
const SNIPPET_KEYS: [&str; 6] = [
    "content",
    "description",
    "extract",
    "summary",
    "snippet",
    "text",
];

/// Drops resolved addresses that may not be contacted, so a public name that
/// resolves to a link-local or metadata address is refused too.
#[derive(Clone, Copy, Debug, Default)]
struct GuardedResolver;

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let allowed: Vec<_> = resolved
                .filter(|a| ene_core::net::allowed_ip(a.ip()))
                .collect();
            if allowed.is_empty() {
                return Err("no allowed addresses".into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The arguments of one search, as the model writes them.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Search {
    #[schemars(length(min = 1, max = 500))]
    query: String,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 20))]
    limit: u8,
}

fn default_limit() -> u8 {
    5
}

impl Search {
    /// Refuses unknown fields and an empty or overlong query. A limit out of
    /// range is not worth a second call, so it is brought into it.
    pub(crate) fn parse(arguments: JsonObject) -> Result<Self, &'static str> {
        let given: Self =
            serde_json::from_value(Value::Object(arguments)).map_err(|_| INVALID_ARGUMENTS)?;
        let query = given.query.trim().to_owned();
        if !(1..=500).contains(&query.chars().count()) {
            return Err(INVALID_QUERY);
        }
        let limit = given.limit.clamp(1, 20);
        Ok(Self { query, limit })
    }
}

/// The search service this process asks. Every error is fixed text, so none can
/// quote the query, the endpoint or the key.
#[derive(Debug)]
pub(crate) struct Client {
    config: Config,
    http: reqwest::Client,
    /// When the public mwmbl service, which allows one request a second, may be
    /// asked again.
    next: Mutex<Instant>,
}

impl Client {
    /// Follows no redirect and uses no proxy, so [`GuardedResolver`] sees every
    /// address it contacts.
    pub(crate) fn new(config: Config) -> Result<Self, &'static str> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(GuardedResolver)
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(25))
            .build()
            .map_err(|_| "the HTTP client could not be started")?;
        Ok(Self {
            config,
            http,
            next: Mutex::new(Instant::now()),
        })
    }

    /// Runs one search and returns the result JSON text.
    pub(crate) async fn search(&self, search: &Search) -> Result<String, &'static str> {
        self.wait_for_turn().await;
        let mut response = self
            .request(search)?
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| REQUEST_FAILED)?
            .error_for_status()
            .map_err(|_| REQUEST_FAILED)?;
        let bytes = bounded_body(&mut response).await?;
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID_RESPONSE)?;
        Ok(parse_hits(self.config.provider, &body, search.limit).to_string())
    }

    async fn wait_for_turn(&self) {
        if self.config.endpoint.host_str() == Some("api.mwmbl.org") {
            let mut next = self.next.lock().await;
            tokio::time::sleep_until(*next).await;
            *next = Instant::now() + Duration::from_secs(1);
        }
    }

    /// The request each service expects.
    fn request(
        &self,
        Search { query, limit }: &Search,
    ) -> Result<reqwest::RequestBuilder, &'static str> {
        let mut url = self.config.endpoint.clone();
        let key = self.config.api_key.as_deref().unwrap_or_default();
        Ok(match self.config.provider {
            Provider::Mwmbl => {
                if !url.path().ends_with('/') {
                    let mut segments = url.path_segments_mut().map_err(|()| REQUEST_FAILED)?;
                    segments.push("");
                }
                self.http.get(url).query(&[("q", query)])
            }
            Provider::Searxng => {
                if !url.path().ends_with("/search") {
                    let mut segments = url.path_segments_mut().map_err(|()| REQUEST_FAILED)?;
                    segments.pop_if_empty().push("search");
                }
                let query = [("q", query.as_str()), ("format", "json")];
                self.http.get(url).query(&query)
            }
            Provider::Brave => self
                .http
                .get(url)
                .header("X-Subscription-Token", key)
                .query(&[("q", query), ("count", &limit.to_string())]),
            Provider::Tavily => self
                .http
                .post(url)
                .bearer_auth(key)
                .json(&json!({"query": query, "max_results": limit})),
            Provider::Exa => self.http.post(url).header("x-api-key", key).json(&json!({
                "query": query, "numResults": limit, "type": "auto",
                "contents": {"highlights": {"maxCharacters": 500}}
            })),
        })
    }
}

/// Reads the response body, refusing it past `MAX_BODY` bytes so a broken or
/// hostile provider cannot exhaust memory.
async fn bounded_body(response: &mut reqwest::Response) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| REQUEST_FAILED)? {
        if bytes.len() + chunk.len() > MAX_BODY {
            return Err(RESPONSE_TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The result JSON shape: the provider label and up to `limit` hits whose
/// URLs are safe http(s) URLs of at most 2048 characters.
fn parse_hits(provider: Provider, data: &Value, limit: u8) -> Value {
    let items = match provider {
        Provider::Brave => data.pointer("/web/results").and_then(Value::as_array),
        Provider::Mwmbl => data.as_array().or_else(|| data["results"].as_array()),
        _ => data["results"].as_array(),
    };
    let hits = items.into_iter().flatten().filter_map(|hit| {
        let url = url::Url::parse(hit["url"].as_str()?).ok()?;
        if !ene_core::net::safe_http_url(&url) || url.as_str().len() > 2048 {
            return None;
        }
        let title = hit["title"].as_str().filter(|v| !v.trim().is_empty());
        let snippet = SNIPPET_KEYS
            .into_iter()
            .find_map(|key| hit[key].as_str())
            .or_else(|| hit["highlights"].as_array()?.first()?.as_str())
            .unwrap_or_default();
        Some(json!({
            "title": truncate(title.unwrap_or(url.as_str()), 300),
            "url": url.as_str(),
            "snippet": truncate(snippet, 500)
        }))
    });
    let hits: Vec<_> = hits.take(usize::from(limit)).collect();
    json!({"provider": provider, "results": hits})
}

fn truncate(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{client, serve};
    use axum::{Json, body::to_bytes, extract::Request};

    fn parse(arguments: Value) -> anyhow::Result<Search> {
        Search::parse(rmcp::model::object(arguments)).map_err(anyhow::Error::msg)
    }

    #[test]
    fn arguments_are_validated() {
        for (given, query, limit) in [
            (json!({"query": "  rust  "}), "rust", 5),
            (json!({"query": "rust", "limit": 0}), "rust", 1),
            (json!({"query": "rust", "limit": 99}), "rust", 20),
            (json!({"query": "rust", "limit": 7}), "rust", 7),
        ] {
            let search = parse(given).expect("valid");
            assert_eq!((search.query.as_str(), search.limit), (query, limit));
        }
        assert!(parse(json!({"query": "x".repeat(500)})).is_ok());
        for given in [
            json!({}),
            json!({"query": ""}),
            json!({"query": "   "}),
            json!({"query": "x".repeat(501)}),
            json!({"query": 42}),
            json!({"query": "rust", "limit": 1.5}),
            json!({"query": "rust", "limit": 300}),
            json!({"query": "rust", "extra": true}),
        ] {
            assert!(parse(given).is_err(), "arguments must be refused");
        }
    }

    #[tokio::test]
    async fn adapters_use_their_request_and_response_formats() -> anyhow::Result<()> {
        let router = axum::Router::new().fallback(|request: Request| async move {
            let (parts, body) = request.into_parts();
            let hit = json!({"title":"Source","url":"https://ex.com/","description":"An answer"});
            let query = parts.uri.query().unwrap_or_default();
            match parts.uri.path() {
                "/mwmbl/" => {
                    assert_eq!(query, "q=rust");
                    Json(json!([hit]))
                }
                "/searx/search" => {
                    assert_eq!(query, "q=rust&format=json");
                    Json(json!({"results":[hit]}))
                }
                "/brave" => {
                    assert_eq!(query, "q=rust&count=1");
                    assert_eq!(parts.headers["x-subscription-token"], "fixture");
                    Json(json!({"web":{"results":[hit]}}))
                }
                path => {
                    let body = to_bytes(body, 1024).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["query"], "rust");
                    match path {
                        "/tavily" => {
                            assert_eq!(parts.headers["authorization"], "Bearer fixture");
                            assert_eq!(body["max_results"], 1);
                        }
                        "/exa" => {
                            assert_eq!(parts.headers["x-api-key"], "fixture");
                            assert_eq!(body["numResults"], 1);
                        }
                        _ => panic!("unexpected path {path}"),
                    }
                    Json(json!({"results":[hit]}))
                }
            }
        });
        let base = serve(router).await?;
        for (provider, path) in [
            (Provider::Mwmbl, "mwmbl"),
            (Provider::Searxng, "searx"),
            (Provider::Brave, "brave"),
            (Provider::Tavily, "tavily"),
            (Provider::Exa, "exa"),
        ] {
            let search = parse(json!({"query": "rust", "limit": 1}))?;
            let client = client(provider, &format!("{base}/{path}"), Some("fixture"))?;
            let text = client.search(&search).await.map_err(anyhow::Error::msg)?;
            let hits: Value = serde_json::from_str(&text)?;
            assert_eq!(hits["results"][0]["url"], "https://ex.com/");
            assert_eq!(hits["provider"], json!(provider));
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversized_and_invalid_responses_are_refused() -> anyhow::Result<()> {
        // SearXNG requests end at `/search`, so the mock routes do too.
        let large = axum::routing::get(|| async { "x".repeat(600 * 1024) });
        let broken = axum::routing::get(|| async { "not json" });
        let router = axum::Router::new()
            .route("/large/search", large)
            .route("/broken/search", broken);
        let base = serve(router).await?;
        let search = parse(json!({"query": "rust"}))?;
        for (path, refusal) in [("large", RESPONSE_TOO_LARGE), ("broken", INVALID_RESPONSE)] {
            let client = client(Provider::Searxng, &format!("{base}/{path}"), None)?;
            assert_eq!(client.search(&search).await, Err(refusal));
        }
        Ok(())
    }

    #[test]
    fn hits_are_filtered_capped_and_truncated() {
        let hit = |url: &str| json!({"title": "T", "url": url, "description": "d"});
        // Refused and over-long URLs are dropped, and the limit caps the hits.
        let long = format!("https://ex.com/{}", "x".repeat(2100));
        let body = json!({"results": [
            hit("ftp://ex.com/"), hit(&long),
            hit("https://ex.com/"), hit("https://ex.org/")
        ]});
        let hits = parse_hits(Provider::Searxng, &body, 1);
        assert_eq!(hits["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(hits["results"][0]["url"], "https://ex.com/");
        // A missing title falls back to the URL; highlights feed the snippet.
        let body = json!({"results":[{"url":"https://ex.com/","highlights":["hi"]}]});
        let exa = parse_hits(Provider::Exa, &body, 5);
        assert_eq!(exa["results"][0]["title"], "https://ex.com/");
        assert_eq!(exa["results"][0]["snippet"], "hi");
        // Titles and snippets are truncated to 300 and 500 characters.
        let text = "x".repeat(600);
        let body = json!({"results":[{
            "title": text.clone(), "url": "https://ex.com/", "description": text
        }]});
        let truncated = parse_hits(Provider::Searxng, &body, 5);
        let first = &truncated["results"][0];
        assert_eq!(first["title"].as_str().map(str::len), Some(300));
        assert_eq!(first["snippet"].as_str().map(str::len), Some(500));
    }
}
