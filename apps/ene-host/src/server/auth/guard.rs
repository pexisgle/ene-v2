//! The `Host` / `Origin` / CORS rules of `docs/api.md` 2-2.
//!
//! [`HostGuard`] is the second layer the doc asks for: a loopback (or
//! explicitly named) `Host`, an `Origin` that is loopback or exactly listed in
//! `ENE_ALLOWED_ORIGINS`, and CORS headers echoed for those origins only —
//! never `*`. The Axum middleware that enforces it lives in
//! [`super::middleware`].

/// The `Host` / `Origin` / CORS rules of `docs/api.md` 2-2.
#[derive(Clone, Debug, Default)]
pub struct HostGuard {
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

impl HostGuard {
    /// A guard that accepts loopback plus these exact authorities and origins.
    pub fn new(allowed_hosts: Vec<String>, allowed_origins: Vec<String>) -> Self {
        Self {
            allowed_hosts: allowed_hosts
                .into_iter()
                .map(|entry| entry.trim().to_ascii_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
            allowed_origins: allowed_origins
                .into_iter()
                .map(|entry| entry.trim().trim_end_matches('/').to_owned())
                .filter(|entry| !entry.is_empty())
                .collect(),
        }
    }

    /// Whether `host` (the `Host` header, or the HTTP/2 authority) names this
    /// host: a loopback name, or one the person listed.
    pub fn accepts_host(&self, host: &str) -> bool {
        let host = host.trim().to_ascii_lowercase();
        is_loopback_authority(&host) || self.allowed_hosts.iter().any(|own| own == &host)
    }

    /// Whether `origin` may be called from a browser: a loopback origin, or one
    /// the person listed exactly.
    pub fn accepts_origin(&self, origin: &str) -> bool {
        let origin = origin.trim().trim_end_matches('/');
        origin_is_loopback(origin) || self.allowed_origins.iter().any(|own| own == origin)
    }

    /// The origin echoed in `Access-Control-Allow-Origin`, when a browser may
    /// read this host's answers. Only an explicitly listed origin is echoed, so
    /// `*` can never appear.
    pub fn cors_origin<'a>(&self, origin: Option<&'a str>) -> Option<&'a str> {
        let origin = origin?;
        self.allowed_origins
            .iter()
            .find(|own| own.as_str() == origin.trim().trim_end_matches('/'))
            .map(|_| origin)
    }
}

/// Whether an authority names this machine.
fn is_loopback_authority(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    // `0.0.0.0` is deliberately absent: a browser that resolves a name to it
    // ("0.0.0.0 Day") would otherwise reach this host as if it were loopback.
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

/// Whether an origin is this machine: a loopback name with any port.
fn origin_is_loopback(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "http" | "https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    is_loopback_authority(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_keeps_loopback_and_listed_authorities_and_echoes_no_wildcard() {
        let guard = HostGuard::new(
            vec!["my-pc.tailnet.ts.net".to_owned()],
            vec!["https://app.example.com".to_owned()],
        );
        for host in [
            "127.0.0.1:8080",
            "localhost:5173",
            "[::1]:5173",
            "my-pc.tailnet.ts.net",
        ] {
            assert!(guard.accepts_host(host), "`{host}` is this host");
        }
        for host in ["evil.example.com", "0.0.0.0:8080"] {
            assert!(!guard.accepts_host(host), "`{host}` is not this host");
        }
        for origin in ["http://localhost:5173", "https://app.example.com"] {
            assert!(
                guard.accepts_origin(origin),
                "`{origin}` may call this host"
            );
        }
        for origin in ["https://evil.example.com", "http://0.0.0.0:5173"] {
            assert!(!guard.accepts_origin(origin), "`{origin}` may not");
        }
        assert_eq!(
            guard.cors_origin(Some("https://app.example.com")),
            Some("https://app.example.com")
        );
        assert_eq!(guard.cors_origin(Some("https://evil.example.com")), None);
        assert_eq!(guard.cors_origin(None), None);
    }
}
