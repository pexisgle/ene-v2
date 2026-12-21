//! The search itself, ported from the host's built-in tool
//! (apps/ene-host/src/web_search.rs): request building per provider, the API
//! key header per provider, mwmbl's one-request-per-second slot, response
//! parsing and the result JSON shape. The HTTP timeout (25 s) and response
//! size limit (512 KiB) are the ones the host had.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{sync::Mutex, time::Instant};

use crate::{config::Provider, net::safe_http_url};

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

/// A failure whose message is fixed text, safe to show the caller: no secrets
/// and no response bodies.
#[derive(Clone, Copy, Debug)]
pub enum Failure {
    InvalidArguments,
    InvalidQuery,
    Cancelled,
    Request,
    ResponseTooLarge,
    InvalidResponse,
}

impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid web_search arguments",
            Self::InvalidQuery => "invalid search query",
            Self::Cancelled => "search cancelled",
            Self::Request => "search request failed",
            Self::ResponseTooLarge => "search response too large",
            Self::InvalidResponse => "the search provider returned an invalid response",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    limit: Option<u8>,
}

/// Validates the tool arguments the same way the host's tool did: unknown
/// fields refused, the query trimmed and 1..=500 characters, the limit
/// defaulted to 5 and clamped to 1..=20.
pub fn parse_arguments(arguments: Option<Map<String, Value>>) -> Result<(String, u8), Failure> {
    let mut search: Search = serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|_| Failure::InvalidArguments)?;
    search.query = search.query.trim().to_owned();
    if !(1..=500).contains(&search.query.chars().count()) {
        return Err(Failure::InvalidQuery);
    }
    let limit = search.limit.unwrap_or(5).clamp(1, 20);
    Ok((search.query, limit))
}

/// Runs one search and returns the result JSON text.
pub async fn search(
    client: &reqwest::Client,
    config: &crate::config::Config,
    query: &str,
    limit: u8,
) -> Result<String, Failure> {
    wait_for_slot(config.provider, &config.endpoint).await;
    let bytes = fetch(
        client,
        config.provider,
        config.endpoint.clone(),
        query,
        limit,
        config.api_key.as_deref(),
    )
    .await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)?;
    Ok(parse_hits(config.provider, &body, limit).to_string())
}

async fn fetch(
    client: &reqwest::Client,
    provider: Provider,
    mut url: url::Url,
    query: &str,
    limit: u8,
    key: Option<&str>,
) -> Result<Vec<u8>, Failure> {
    let key = key.unwrap_or_default();
    let request = match provider {
        Provider::Mwmbl => {
            if !url.path().ends_with('/') {
                url.path_segments_mut()
                    .map_err(|_| Failure::Request)?
                    .push("");
            }
            client.get(url).query(&[("q", query)])
        }
        Provider::Searxng => {
            if !url.path().ends_with("/search") {
                url.path_segments_mut()
                    .map_err(|_| Failure::Request)?
                    .pop_if_empty()
                    .push("search");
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
            "query": query,
            "numResults": limit,
            "type": "auto",
            "contents": {"highlights": {"maxCharacters": 500}}
        })),
    };
    let mut response = request
        .header(
            reqwest::header::USER_AGENT,
            concat!("ene-web-search/", env!("CARGO_PKG_VERSION")),
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .map_err(|_| Failure::Request)?
        .error_for_status()
        .map_err(|_| Failure::Request)?;
    bounded_body(&mut response, 512 * 1024).await
}

/// Reads the response body, refusing it past `limit` bytes like the host did.
async fn bounded_body(response: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Request)? {
        if bytes.len() + chunk.len() > limit {
            return Err(Failure::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The result JSON shape the host's tool produced, with the provider name as
/// the source label.
fn parse_hits(provider: Provider, data: &Value, limit: u8) -> Value {
    let items = match provider {
        Provider::Brave => data.pointer("/web/results").and_then(Value::as_array),
        Provider::Mwmbl => data.as_array().or_else(|| data["results"].as_array()),
        _ => data["results"].as_array(),
    };
    let hits: Vec<_> = items
        .into_iter()
        .flatten()
        .filter_map(|hit| {
            let url = url::Url::parse(hit["url"].as_str()?).ok()?;
            if !safe_http_url(&url) || url.as_str().len() > 2048 {
                return None;
            }
            let title = hit["title"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(url.as_str());
            let snippet = [
                "content",
                "description",
                "extract",
                "summary",
                "snippet",
                "text",
            ]
            .into_iter()
            .find_map(|key| hit[key].as_str())
            .or_else(|| {
                hit["highlights"]
                    .as_array()
                    .and_then(|items| items.first())
                    .and_then(Value::as_str)
            })
            .unwrap_or_default();
            Some(json!({
                "title": truncate(title, 300),
                "url": url.as_str(),
                "snippet": truncate(snippet, 500)
            }))
        })
        .take(usize::from(limit))
        .collect();
    json!({"provider": provider.name(), "results": hits})
}

/// The host's character-bound truncate.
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

    fn arguments(value: Value) -> Option<Map<String, Value>> {
        match value {
            Value::Object(map) => Some(map),
            _ => None,
        }
    }

    #[test]
    fn arguments_are_validated_like_the_host_tool() {
        // The query is trimmed and the limit defaults to 5.
        let (query, limit) =
            parse_arguments(arguments(json!({"query": "  rust  "}))).expect("valid arguments");
        assert_eq!(query, "rust");
        assert_eq!(limit, 5);
        // The limit is clamped into 1..=20 like the host did.
        let (_, limit) =
            parse_arguments(arguments(json!({"query": "rust", "limit": 0}))).expect("valid");
        assert_eq!(limit, 1);
        let (_, limit) =
            parse_arguments(arguments(json!({"query": "rust", "limit": 99}))).expect("valid");
        assert_eq!(limit, 20);
        let (_, limit) =
            parse_arguments(arguments(json!({"query": "rust", "limit": 7}))).expect("valid");
        assert_eq!(limit, 7);
    }

    #[test]
    fn invalid_arguments_are_refused() {
        for arguments in [
            None,
            arguments(json!({})),
            arguments(json!({"query": ""})),
            arguments(json!({"query": "   "})),
            arguments(json!({"query": "x".repeat(501)})),
            arguments(json!({"query": 42})),
            arguments(json!({"query": "rust", "limit": 1.5})),
            arguments(json!({"query": "rust", "limit": 300})),
            arguments(json!({"query": "rust", "extra": true})),
        ] {
            assert!(
                parse_arguments(arguments).is_err(),
                "arguments must be refused"
            );
        }
        // 500 characters exactly is still valid.
        assert!(parse_arguments(arguments(json!({"query": "x".repeat(500)}))).is_ok());
    }

    #[test]
    fn hits_are_parsed_per_provider_and_unsafe_urls_dropped() {
        let hit =
            json!({"title": "Source", "url": "https://example.com/", "description": "An answer"});
        let brave = parse_hits(
            Provider::Brave,
            &json!({"web": {"results": [hit.clone()]} }),
            5,
        );
        assert_eq!(brave["provider"], "brave");
        assert_eq!(brave["results"][0]["url"], "https://example.com/");
        assert_eq!(brave["results"][0]["snippet"], "An answer");
        let mwmbl = parse_hits(Provider::Mwmbl, &json!([hit.clone()]), 5);
        assert_eq!(mwmbl["results"][0]["title"], "Source");
        let searxng = parse_hits(Provider::Searxng, &json!({"results": [hit.clone()]}), 5);
        assert_eq!(searxng["results"][0]["url"], "https://example.com/");
        // Result URLs must be safe http(s) URLs, and the limit caps the hits.
        let mixed = parse_hits(
            Provider::Searxng,
            &json!({"results": [
                hit.clone(),
                {"title": "metadata", "url": "http://169.254.169.254/latest"},
                {"title": "credentials", "url": "https://user@example.com/"},
                {"title": "second", "url": "https://example.org/"}
            ]}),
            1,
        );
        assert_eq!(mixed["results"].as_array().map(Vec::len), Some(1));
        assert_eq!(mixed["results"][0]["url"], "https://example.com/");
        // A missing title falls back to the URL, highlights to the snippet.
        let exa = parse_hits(
            Provider::Exa,
            &json!({"results": [{"url": "https://example.com/", "highlights": ["hi"]}]}),
            5,
        );
        assert_eq!(exa["results"][0]["title"], "https://example.com/");
        assert_eq!(exa["results"][0]["snippet"], "hi");
    }

    #[tokio::test]
    async fn adapters_use_their_respective_request_and_response_formats() -> anyhow::Result<()> {
        let router = axum::Router::new().fallback(|request: Request| async move {
            let (parts, body) = request.into_parts();
            let url = parts.uri;
            let query = url.query().unwrap_or_default();
            let hit =
                json!({"title":"Source","url":"https://example.com/","description":"An answer"});
            let key = |name| {
                parts
                    .headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
            };
            match url.path() {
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
                    assert_eq!(key("x-subscription-token"), Some("fixture"));
                    Json(json!({"web":{"results":[hit]}}))
                }
                path => {
                    let adapter = path.to_owned();
                    if adapter == "/tavily" {
                        assert_eq!(key("authorization"), Some("Bearer fixture"));
                    } else {
                        assert_eq!(&adapter, "/exa");
                        assert_eq!(key("x-api-key"), Some("fixture"));
                    }
                    let body = to_bytes(body, 1024).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["query"], "rust");
                    assert_eq!(
                        body[if adapter == "/tavily" {
                            "max_results"
                        } else {
                            "numResults"
                        }],
                        1
                    );
                    Json(json!({"results":[hit]}))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = crate::net::client_builder().build()?;
        for (provider, path) in [
            (Provider::Mwmbl, "mwmbl"),
            (Provider::Searxng, "searx"),
            (Provider::Brave, "brave"),
            (Provider::Tavily, "tavily"),
            (Provider::Exa, "exa"),
        ] {
            let bytes = fetch(
                &client,
                provider,
                format!("{base}/{path}").parse()?,
                "rust",
                1,
                Some("fixture"),
            )
            .await
            .map_err(|failure| anyhow::anyhow!(failure.message()))?;
            let hits = parse_hits(provider, &serde_json::from_slice(&bytes)?, 1);
            assert_eq!(hits["results"][0]["url"], "https://example.com/");
            assert_eq!(hits["provider"], provider.name());
        }
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn oversized_and_invalid_responses_are_refused() -> anyhow::Result<()> {
        // SearXNG requests end at `/search`, so the mock routes do too.
        let router = axum::Router::new()
            .route(
                "/large/search",
                axum::routing::get(|| async { "x".repeat(600 * 1024) }),
            )
            .route(
                "/broken/search",
                axum::routing::get(|| async { "not json" }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = crate::net::client_builder().build()?;
        let config = |path: &str| crate::config::Config {
            provider: Provider::Searxng,
            endpoint: format!("{base}/{path}").parse().expect("url"),
            api_key: None,
        };
        let error = search(&client, &config("large"), "rust", 5)
            .await
            .expect_err("the body exceeds the limit");
        assert!(matches!(error, Failure::ResponseTooLarge));
        let error = search(&client, &config("broken"), "rust", 5)
            .await
            .expect_err("the body is not JSON");
        assert!(matches!(error, Failure::InvalidResponse));
        fixture.abort();
        Ok(())
    }
}
