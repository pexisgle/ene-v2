//! The search itself: per-provider request building, response parsing and the
//! result JSON shape, behind a guarded HTTP client.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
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

/// mwmbl allows one request per second per client.
static MWMBL_NEXT: Mutex<Option<Instant>> = Mutex::const_new(None);

async fn wait_for_slot(provider: Provider, url: &url::Url) {
    if matches!(provider, Provider::Mwmbl) && url.host_str() == Some("api.mwmbl.org") {
        let mut next = MWMBL_NEXT.lock().await;
        if let Some(deadline) = *next {
            tokio::time::sleep_until(deadline).await;
        }
        *next = Some(Instant::now() + Duration::from_secs(1));
    }
}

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

/// A client with no redirects, no proxy and the address guard above.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(GuardedResolver)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    limit: Option<u8>,
}

/// Validates the tool arguments: unknown fields refused, the query trimmed
/// and 1..=500 characters, the limit defaulted to 5 and clamped to 1..=20.
pub fn parse_arguments(
    arguments: Option<Map<String, Value>>,
) -> Result<(String, u8), &'static str> {
    let mut search: Search = serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|_| INVALID_ARGUMENTS)?;
    search.query = search.query.trim().to_owned();
    if !(1..=500).contains(&search.query.chars().count()) {
        return Err(INVALID_QUERY);
    }
    Ok((search.query, search.limit.unwrap_or(5).clamp(1, 20)))
}

/// Runs one search and returns the result JSON text.
pub async fn search(
    client: &reqwest::Client,
    config: &Config,
    query: &str,
    limit: u8,
) -> Result<String, &'static str> {
    wait_for_slot(config.provider, &config.endpoint).await;
    let mut url = config.endpoint.clone();
    let key = config.api_key.as_deref().unwrap_or_default();
    let request = match config.provider {
        Provider::Mwmbl => {
            if !url.path().ends_with('/') {
                let mut segments = url.path_segments_mut().map_err(|_| REQUEST_FAILED)?;
                segments.push("");
            }
            client.get(url).query(&[("q", query)])
        }
        Provider::Searxng => {
            if !url.path().ends_with("/search") {
                let mut segments = url.path_segments_mut().map_err(|_| REQUEST_FAILED)?;
                segments.pop_if_empty().push("search");
            }
            client.get(url).query(&[("q", query), ("format", "json")])
        }
        Provider::Brave => client
            .get(url)
            .header("X-Subscription-Token", key)
            .query(&[("q", query), ("count", &limit.to_string())]),
        Provider::Tavily => client
            .post(url)
            .bearer_auth(key)
            .json(&json!({"query": query, "max_results": limit})),
        Provider::Exa => client.post(url).header("x-api-key", key).json(&json!({
            "query": query, "numResults": limit, "type": "auto",
            "contents": {"highlights": {"maxCharacters": 500}}
        })),
    };
    let mut response = request
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .map_err(|_| REQUEST_FAILED)?
        .error_for_status()
        .map_err(|_| REQUEST_FAILED)?;
    let bytes = bounded_body(&mut response).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID_RESPONSE)?;
    Ok(parse_hits(config.provider, &body, limit).to_string())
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
    let mut hits = Vec::new();
    for hit in items.into_iter().flatten() {
        let Some(url) = hit["url"].as_str().and_then(|u| url::Url::parse(u).ok()) else {
            continue;
        };
        if hits.len() >= usize::from(limit)
            || !ene_core::net::safe_http_url(&url)
            || url.as_str().len() > 2048
        {
            continue;
        }
        let title = hit["title"].as_str().filter(|v| !v.trim().is_empty());
        let snippet = SNIPPET_KEYS
            .into_iter()
            .find_map(|key| hit[key].as_str())
            .or_else(|| hit["highlights"].as_array()?.first()?.as_str())
            .unwrap_or_default();
        hits.push(json!({
            "title": truncate(title.unwrap_or(url.as_str()), 300),
            "url": url.as_str(),
            "snippet": truncate(snippet, 500)
        }));
    }
    json!({"provider": provider.spec().0, "results": hits})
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
    use axum::{Json, body::to_bytes, extract::Request};

    fn args(value: &Value) -> Option<Map<String, Value>> {
        value.as_object().cloned()
    }

    #[test]
    fn arguments_are_validated() {
        for (given, query, limit) in [
            (json!({"query": "  rust  "}), "rust", 5),
            (json!({"query": "rust", "limit": 0}), "rust", 1),
            (json!({"query": "rust", "limit": 99}), "rust", 20),
            (json!({"query": "rust", "limit": 7}), "rust", 7),
        ] {
            let (actual_query, actual_limit) = parse_arguments(args(&given)).expect("valid");
            assert_eq!((actual_query.as_str(), actual_limit), (query, limit));
        }
        assert!(parse_arguments(args(&json!({"query": "x".repeat(500)}))).is_ok());
        for given in [
            None,
            args(&json!({})),
            args(&json!({"query": ""})),
            args(&json!({"query": "   "})),
            args(&json!({"query": "x".repeat(501)})),
            args(&json!({"query": 42})),
            args(&json!({"query": "rust", "limit": 1.5})),
            args(&json!({"query": "rust", "limit": 300})),
            args(&json!({"query": "rust", "extra": true})),
        ] {
            assert!(parse_arguments(given).is_err(), "arguments must be refused");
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = client_builder().build()?;
        for (provider, path) in [
            (Provider::Mwmbl, "mwmbl"),
            (Provider::Searxng, "searx"),
            (Provider::Brave, "brave"),
            (Provider::Tavily, "tavily"),
            (Provider::Exa, "exa"),
        ] {
            let config = Config {
                provider,
                endpoint: format!("{base}/{path}").parse()?,
                api_key: Some("fixture".into()),
            };
            let text = search(&client, &config, "rust", 1).await;
            let hits: Value = serde_json::from_str(&text.map_err(anyhow::Error::msg)?)?;
            assert_eq!(hits["results"][0]["url"], "https://ex.com/");
            assert_eq!(hits["provider"], provider.spec().0);
        }
        fixture.abort();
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = client_builder().build()?;
        let config = |path: &str| Config {
            provider: Provider::Searxng,
            endpoint: format!("{base}/{path}").parse().expect("url"),
            api_key: None,
        };
        let error = search(&client, &config("large"), "rust", 5).await;
        assert_eq!(error, Err(RESPONSE_TOO_LARGE));
        let error = search(&client, &config("broken"), "rust", 5).await;
        assert_eq!(error, Err(INVALID_RESPONSE));
        fixture.abort();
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
