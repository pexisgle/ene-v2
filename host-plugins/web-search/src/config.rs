//! Configuration read once from the process environment at startup.

use serde::Deserialize;
use serde_json::Value;

const NO_PROVIDER: &str =
    "ENE_WEB_SEARCH_PROVIDER is not set (mwmbl, searxng, brave, tavily or exa)";
const BAD_PROVIDER: &str =
    "ENE_WEB_SEARCH_PROVIDER must be one of mwmbl, searxng, brave, tavily, exa";
const BAD_ENDPOINT: &str = "ENE_WEB_SEARCH_ENDPOINT is not a valid endpoint \
     (https required except loopback, no credentials, query or fragment)";
const BRAVE_URL: &str = "https://api.search.brave.com/res/v1/web/search";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Mwmbl,
    Searxng,
    Brave,
    Tavily,
    Exa,
}

impl Provider {
    /// The result-JSON label, default endpoint and key requirement.
    pub fn spec(self) -> (&'static str, Option<&'static str>, bool) {
        match self {
            Self::Mwmbl => ("mwmbl", Some("https://api.mwmbl.org/api/v2/search/"), false),
            Self::Searxng => ("searxng", None, false),
            Self::Brave => ("brave", Some(BRAVE_URL), true),
            Self::Tavily => ("tavily", Some("https://api.tavily.com/search"), true),
            Self::Exa => ("exa", Some("https://api.exa.ai/search"), true),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub provider: Provider,
    pub endpoint: url::Url,
    pub api_key: Option<String>,
}

/// Reads the three ENE_WEB_SEARCH_* variables; an empty value counts as unset.
pub fn from_env() -> Result<Config, String> {
    let var = |name: &str| std::env::var(name).ok();
    from_lookup(
        var("ENE_WEB_SEARCH_PROVIDER").as_deref(),
        var("ENE_WEB_SEARCH_ENDPOINT").as_deref(),
        var("ENE_WEB_SEARCH_API_KEY").as_deref(),
    )
}

/// Builds the configuration from the three values; error text never quotes a value.
pub fn from_lookup(
    provider: Option<&str>,
    endpoint: Option<&str>,
    api_key: Option<&str>,
) -> Result<Config, String> {
    let provider: Provider = match provider.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => serde_json::from_value(Value::String(value.to_owned()))
            .map_err(|_| String::from(BAD_PROVIDER))?,
        None => return Err(String::from(NO_PROVIDER)),
    };
    let (name, default, key_required) = provider.spec();
    let endpoint = match endpoint.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => value.to_owned(),
        None => default
            .ok_or_else(|| format!("ENE_WEB_SEARCH_ENDPOINT is required for the {name} provider"))?
            .to_owned(),
    };
    let endpoint =
        ene_core::net::service_url(&endpoint).ok_or_else(|| String::from(BAD_ENDPOINT))?;
    let api_key = api_key.filter(|key| !key.is_empty()).map(str::to_owned);
    if key_required && api_key.is_none() {
        return Err(format!(
            "ENE_WEB_SEARCH_API_KEY is required for the {name} provider"
        ));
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
            ("brave", Some("fixture"), BRAVE_URL),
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
