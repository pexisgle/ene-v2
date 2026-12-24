//! Configuration read once from the process environment at startup.

use serde::{Deserialize, Serialize};
use serde_json::Value;

const BAD_PROVIDER: &str =
    "ENE_WEB_SEARCH_PROVIDER must be one of mwmbl, searxng, brave, tavily, exa";
const BAD_ENDPOINT: &str = "ENE_WEB_SEARCH_ENDPOINT is not a valid endpoint \
     (https required except loopback, no credentials, query or fragment)";
const NO_ENDPOINT: &str = "ENE_WEB_SEARCH_ENDPOINT is required for this provider";
const NO_KEY: &str = "ENE_WEB_SEARCH_API_KEY is required for this provider";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Mwmbl,
    Searxng,
    Brave,
    Tavily,
    Exa,
}

impl Provider {
    /// Where the service answers. SearXNG is run by whoever uses it, so it has
    /// no address of its own.
    fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Mwmbl => Some("https://api.mwmbl.org/api/v2/search/"),
            Self::Searxng => None,
            Self::Brave => Some("https://api.search.brave.com/res/v1/web/search"),
            Self::Tavily => Some("https://api.tavily.com/search"),
            Self::Exa => Some("https://api.exa.ai/search"),
        }
    }

    fn needs_key(self) -> bool {
        matches!(self, Self::Brave | Self::Tavily | Self::Exa)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub provider: Provider,
    pub endpoint: url::Url,
    pub api_key: Option<String>,
}

/// Reads the three ENE_WEB_SEARCH_* variables; an empty value counts as unset.
pub(crate) fn from_env() -> Result<Config, &'static str> {
    let var = |name: &str| std::env::var(name).ok();
    from_lookup(
        var("ENE_WEB_SEARCH_PROVIDER").as_deref(),
        var("ENE_WEB_SEARCH_ENDPOINT").as_deref(),
        var("ENE_WEB_SEARCH_API_KEY").as_deref(),
    )
}

/// Builds the configuration from the three values. An error is fixed text, so it
/// cannot quote a value.
pub(crate) fn from_lookup(
    provider: Option<&str>,
    endpoint: Option<&str>,
    api_key: Option<&str>,
) -> Result<Config, &'static str> {
    let given = |value: Option<&str>| {
        let value = value?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let provider = Value::String(given(provider).ok_or(BAD_PROVIDER)?);
    let provider: Provider = serde_json::from_value(provider).map_err(|_| BAD_PROVIDER)?;
    let endpoint = given(endpoint)
        .or_else(|| provider.default_endpoint().map(str::to_owned))
        .ok_or(NO_ENDPOINT)?;
    let endpoint = ene_core::net::service_url(&endpoint).ok_or(BAD_ENDPOINT)?;
    let api_key = given(api_key);
    if provider.needs_key() && api_key.is_none() {
        return Err(NO_KEY);
    }
    Ok(Config {
        provider,
        endpoint,
        api_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_errors_and_defaults() {
        for (provider, endpoint, key, variable) in [
            (None, None, None, "PROVIDER"),
            (Some("duckduckgo"), None, None, "PROVIDER"),
            (Some("searxng"), None, None, "ENDPOINT"),
            (Some("brave"), None, None, "API_KEY"),
            (Some("tavily"), None, Some(""), "API_KEY"),
            (Some("exa"), None, None, "API_KEY"),
            (Some("mwmbl"), Some("http://x/"), None, "ENDPOINT"),
            (Some("mwmbl"), Some("https://x/?q=1"), None, "ENDPOINT"),
            (Some("mwmbl"), Some("https://x/#f"), None, "ENDPOINT"),
            (Some("mwmbl"), Some("nope"), None, "ENDPOINT"),
        ] {
            let error = from_lookup(provider, endpoint, key).expect_err("refused");
            assert!(error.contains(variable), "{error}");
            for value in [endpoint, key].into_iter().flatten().map(str::trim) {
                if !value.is_empty() {
                    assert!(!error.contains(value));
                }
            }
        }
        let ok = |p, e, k| from_lookup(Some(p), e, k).expect("valid");
        let mwmbl = "https://api.mwmbl.org/api/v2/search/";
        for (p, key, url) in [
            ("mwmbl", None, mwmbl),
            (
                "brave",
                Some("fixture"),
                "https://api.search.brave.com/res/v1/web/search",
            ),
            ("tavily", Some("fixture"), "https://api.tavily.com/search"),
            ("exa", Some("fixture"), "https://api.exa.ai/search"),
        ] {
            assert_eq!(ok(p, None, key).endpoint.as_str(), url);
        }
        // SearXNG has no default endpoint; loopback http is allowed for local servers.
        let config = ok("searxng", Some("https://searx.example"), None);
        assert_eq!(config.endpoint.as_str(), "https://searx.example/");
        let config = ok("mwmbl", Some("http://127.0.0.1:8080/"), Some(""));
        assert_eq!(config.endpoint.as_str(), "http://127.0.0.1:8080/");
        assert_eq!(config.api_key, None);
        // An empty endpoint counts as unset, and mwmbl ignores the key.
        let config = ok("mwmbl", Some(""), Some("ignored"));
        assert_eq!(config.endpoint.as_str(), mwmbl);
        assert_eq!(config.api_key.as_deref(), Some("ignored"));
    }
}
