//! Configuration read once from the process environment at startup.

use crate::net::check_endpoint;

/// The search service the tool sends queries to. The names match the host's
/// search connection adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Mwmbl,
    Searxng,
    Brave,
    Tavily,
    Exa,
}

impl Provider {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "mwmbl" => Some(Self::Mwmbl),
            "searxng" => Some(Self::Searxng),
            "brave" => Some(Self::Brave),
            "tavily" => Some(Self::Tavily),
            "exa" => Some(Self::Exa),
            _ => None,
        }
    }

    /// The label the result JSON carries as its source.
    pub fn name(self) -> &'static str {
        match self {
            Self::Mwmbl => "mwmbl",
            Self::Searxng => "searxng",
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Exa => "exa",
        }
    }

    /// The endpoint the host's search presets default to; SearXNG has none.
    fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Mwmbl => Some("https://api.mwmbl.org/api/v2/search/"),
            Self::Searxng => None,
            Self::Brave => Some("https://api.search.brave.com/res/v1/web/search"),
            Self::Tavily => Some("https://api.tavily.com/search"),
            Self::Exa => Some("https://api.exa.ai/search"),
        }
    }

    fn requires_key(self) -> bool {
        matches!(self, Self::Brave | Self::Tavily | Self::Exa)
    }
}

/// Everything a call needs, resolved once at startup.
#[derive(Clone, Debug)]
pub struct Config {
    pub provider: Provider,
    pub endpoint: url::Url,
    pub api_key: Option<String>,
}

/// Reads `ENE_WEB_SEARCH_PROVIDER`, `ENE_WEB_SEARCH_ENDPOINT` and
/// `ENE_WEB_SEARCH_API_KEY`. The error text is fixed wording that is safe to
/// show the user; it never quotes the environment, so no secret can leak
/// through it.
pub fn from_env() -> Result<Config, String> {
    from_lookup(
        std::env::var("ENE_WEB_SEARCH_PROVIDER").ok().as_deref(),
        std::env::var("ENE_WEB_SEARCH_ENDPOINT").ok().as_deref(),
        std::env::var("ENE_WEB_SEARCH_API_KEY").ok().as_deref(),
    )
}

/// Builds the configuration from the three values, so tests can drive it
/// without touching the process environment.
pub fn from_lookup(
    provider: Option<&str>,
    endpoint: Option<&str>,
    api_key: Option<&str>,
) -> Result<Config, String> {
    let provider = match provider.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => Provider::parse(value).ok_or_else(|| {
            String::from(
                "ENE_WEB_SEARCH_PROVIDER must be one of mwmbl, searxng, brave, tavily, exa",
            )
        })?,
        None => {
            return Err(String::from(
                "ENE_WEB_SEARCH_PROVIDER is not set (mwmbl, searxng, brave, tavily or exa)",
            ));
        }
    };
    let endpoint = match endpoint.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.to_owned(),
        None => provider
            .default_endpoint()
            .ok_or_else(|| {
                format!(
                    "ENE_WEB_SEARCH_ENDPOINT is required for the {} provider",
                    provider.name()
                )
            })?
            .to_owned(),
    };
    let endpoint = check_endpoint(&endpoint).ok_or_else(|| {
        String::from(
            "ENE_WEB_SEARCH_ENDPOINT is not a valid endpoint \
             (https required except loopback, no credentials, query or fragment)",
        )
    })?;
    let api_key = api_key.filter(|key| !key.is_empty()).map(str::to_owned);
    if provider.requires_key() && api_key.is_none() {
        return Err(format!(
            "ENE_WEB_SEARCH_API_KEY is required for the {} provider",
            provider.name()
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
    fn provider_defaults_match_the_host_presets() {
        let config = from_lookup(Some("mwmbl"), None, None).expect("mwmbl needs no key");
        assert_eq!(
            config.endpoint.as_str(),
            "https://api.mwmbl.org/api/v2/search/"
        );
        assert_eq!(config.api_key, None);
        let config = from_lookup(Some("brave"), None, Some("fixture")).expect("key given");
        assert_eq!(
            config.endpoint.as_str(),
            "https://api.search.brave.com/res/v1/web/search"
        );
        let config = from_lookup(Some("tavily"), None, Some("fixture")).expect("key given");
        assert_eq!(config.endpoint.as_str(), "https://api.tavily.com/search");
        let config = from_lookup(Some("exa"), None, Some("fixture")).expect("key given");
        assert_eq!(config.endpoint.as_str(), "https://api.exa.ai/search");
    }

    #[test]
    fn missing_provider_is_explained() {
        let error = from_lookup(None, None, None).expect_err("no provider");
        assert!(error.contains("ENE_WEB_SEARCH_PROVIDER"), "{error}");
        let error = from_lookup(Some("duckduckgo"), None, None).expect_err("unknown provider");
        assert!(error.contains("ENE_WEB_SEARCH_PROVIDER"), "{error}");
    }

    #[test]
    fn searxng_requires_an_endpoint() {
        let error = from_lookup(Some("searxng"), None, None).expect_err("no default endpoint");
        assert!(error.contains("ENE_WEB_SEARCH_ENDPOINT"), "{error}");
        let config = from_lookup(Some("searxng"), Some("https://search.example.com"), None)
            .expect("endpoint given");
        assert_eq!(config.endpoint.as_str(), "https://search.example.com/");
    }

    #[test]
    fn keyed_providers_require_a_key() {
        for provider in ["brave", "tavily", "exa"] {
            let error = from_lookup(Some(provider), None, None).expect_err("no key");
            assert!(error.contains("ENE_WEB_SEARCH_API_KEY"), "{error}");
            let error = from_lookup(Some(provider), None, Some("")).expect_err("empty key");
            assert!(error.contains("ENE_WEB_SEARCH_API_KEY"), "{error}");
        }
        // mwmbl and searxng ignore the key.
        assert!(from_lookup(Some("mwmbl"), None, Some("ignored")).is_ok());
    }

    #[test]
    fn invalid_endpoints_are_refused() {
        for endpoint in [
            "http://api.mwmbl.org/api/v2/search/", // plain http off loopback
            "https://user:pass@example.com/",      // credentials
            "https://example.com/search?q=x",      // query
            "https://example.com/search#frag",     // fragment
            "ftp://example.com/",                  // scheme
            "not a url",
        ] {
            let error = from_lookup(Some("mwmbl"), Some(endpoint), None)
                .expect_err("endpoint must be refused");
            assert!(
                error.contains("ENE_WEB_SEARCH_ENDPOINT"),
                "{endpoint}: {error}"
            );
        }
        // Loopback http is allowed, which is what the tests' mock server uses.
        assert!(from_lookup(Some("mwmbl"), Some("http://127.0.0.1:8080/search"), None).is_ok());
    }
}
