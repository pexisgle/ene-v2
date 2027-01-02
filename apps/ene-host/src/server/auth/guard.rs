//! The `Host` / `Origin` rules of `docs/api.md` 2-2.
//!
//! [`HostGuard`] is the second layer the doc asks for: a loopback (or
//! explicitly named) `Host`, and an `Origin` that is loopback or exactly
//! listed in `ENE_ALLOWED_ORIGINS`. The CORS answers themselves are built by
//! [`super::middleware::cors_layer`] from the same normalized allowlist, so
//! `*` can never appear. The Axum middleware that enforces the rules lives in
//! [`super::middleware`].
//!
//! The loopback checks themselves live in [`ene_domain::net`], shared with
//! the kernel so the boundaries cannot drift apart.

/// The `Host` / `Origin` rules of `docs/api.md` 2-2.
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
        ene_domain::net::is_loopback_authority(&host)
            || self.allowed_hosts.iter().any(|own| own == &host)
    }

    /// Whether `origin` may be called from a browser: a loopback origin, or one
    /// the person listed exactly.
    pub fn accepts_origin(&self, origin: &str) -> bool {
        let origin = origin.trim().trim_end_matches('/');
        ene_domain::net::is_loopback_origin(origin)
            || self.allowed_origins.iter().any(|own| own == origin)
    }

    /// The normalized allowlist of browser origins, exactly as
    /// [`super::middleware::cors_layer`] echoes them — never `*`.
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_keeps_loopback_and_listed_authorities_and_origins() {
        let guard = HostGuard::new(
            vec!["my-pc.tailnet.ts.net".to_owned()],
            vec!["https://app.example.com/".to_owned()],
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
            guard.allowed_origins(),
            &["https://app.example.com".to_owned()],
            "the allowlist is normalized for the CORS layer"
        );
    }
}
