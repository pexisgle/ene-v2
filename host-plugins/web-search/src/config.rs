//! Configuration read once from the process environment at startup.

use serde::Deserialize;
use serde_json::Value;

const NO_PROVIDER: &str =
    "ENE_WEB_SEARCH_PROVIDER is not set (mwmbl, searxng, brave, tavily or exa)";
const BAD_PROVIDER: &str =
    "ENE_WEB_SEARCH_PROVIDER must be one of mwmbl, searxng, brave, tavily, exa";
const BAD_ENDPOINT: &str = "ENE_WEB_SEARCH_ENDPOINT is not a valid endpoint \
     (https required except loopback, no credentials, query or fragment)";

/// The search service the tool sends queries to.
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
    /// The result-JSON label, the default endpoint and whether a key is required.
    pub fn spec(self) -> (&'static str, Option<&'static str>, bool) {
        match self {
            Self::Mwmbl => ("mwmbl", Some("https://api.mwmbl.org/api/v2/search/"), false),
            Self::Searxng => ("searxng", None, false),
            Self::Brave => (
                "brave",
                Some("https://api.search.brave.com/res/v1/web/search"),
                true,
            ),
            Self::Tavily => ("tavily", Some("https://api.tavily.com/search"), true),
            Self::Exa => ("exa", Some("https://api.exa.ai/search"), true),
        }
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
/// `ENE_WEB_SEARCH_API_KEY`; an empty value counts as unset.
pub fn from_env() -> Result<Config, String> {
    let var = |name| std::env::var(name).ok();
    from_lookup(
        var("ENE_WEB_SEARCH_PROVIDER").as_deref(),
        var("ENE_WEB_SEARCH_ENDPOINT").as_deref(),
        var("ENE_WEB_SEARCH_API_KEY").as_deref(),
    )
}

/// Builds the configuration from the three values so tests can drive it
/// without touching the process environment. Error text is fixed wording that
/// names the variable and never quotes a value, so no secret can leak through
/// it.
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
    let endpoint = check_endpoint(&endpoint).ok_or_else(|| String::from(BAD_ENDPOINT))?;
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

/// https is required except for loopback hosts, and a query or fragment is
/// refused, on top of the shared safe-URL check.
fn check_endpoint(endpoint: &str) -> Option<url::Url> {
    let url = url::Url::parse(endpoint)
        .ok()
        .filter(ene_core::net::safe_http_url)?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    if !(url.scheme() == "https" || loopback) || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_the_variable_and_never_quote_a_value() {
        for (provider, endpoint, key, variable) in [
            (None, None, None, "PROVIDER"),
            (Some("duckduckgo"), None, None, "PROVIDER"),
            (Some(" "), None, None, "PROVIDER"),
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
            for value in [endpoint, key].into_iter().flatten() {
                let value = value.trim();
                if !value.is_empty() {
                    assert!(!error.contains(value), "quoted {value:?} in {error}");
                }
            }
        }
    }

    #[test]
    fn defaults_and_special_endpoints_resolve() {
        let ep = |p, key| from_lookup(Some(p), None, key).expect("valid").endpoint;
        assert_eq!(
            ep("mwmbl", None).as_str(),
            "https://api.mwmbl.org/api/v2/search/"
        );
        assert_eq!(
            ep("brave", Some("fixture")).as_str(),
            "https://api.search.brave.com/res/v1/web/search"
        );
        assert_eq!(
            ep("tavily", Some("fixture")).as_str(),
            "https://api.tavily.com/search"
        );
        assert_eq!(
            ep("exa", Some("fixture")).as_str(),
            "https://api.exa.ai/search"
        );
        // SearXNG has no default endpoint; loopback http is allowed for local servers.
        let config =
            from_lookup(Some("searxng"), Some("https://searx.example"), None).expect("valid");
        assert_eq!(config.endpoint.as_str(), "https://searx.example/");
        assert_eq!(config.provider.spec().0, "searxng");
        let config =
            from_lookup(Some("mwmbl"), Some("http://127.0.0.1:8080/"), Some("")).expect("valid");
        assert_eq!(config.endpoint.as_str(), "http://127.0.0.1:8080/");
        assert_eq!(config.api_key, None);
        // An empty endpoint counts as unset, and mwmbl ignores the key.
        let config = from_lookup(Some("mwmbl"), Some(""), Some("ignored")).expect("valid");
        assert_eq!(
            config.endpoint.as_str(),
            "https://api.mwmbl.org/api/v2/search/"
        );
        assert_eq!(config.api_key.as_deref(), Some("ignored"));
    }
}
