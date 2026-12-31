//! The `Host` / `Origin` rules of `docs/api.md` 2-2.
//!
//! [`HostGuard`] is the second layer the doc asks for: a loopback (or
//! explicitly named) `Host`, and an `Origin` that is loopback or exactly
//! listed in `ENE_ALLOWED_ORIGINS`. The CORS answers themselves are built by
//! [`super::middleware::cors_layer`] from the same normalized allowlist, so
//! `*` can never appear. The Axum middleware that enforces the rules lives in
//! [`super::middleware`].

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
        is_loopback_authority(&host) || self.allowed_hosts.iter().any(|own| own == &host)
    }

    /// Whether `origin` may be called from a browser: a loopback origin, or one
    /// the person listed exactly.
    pub fn accepts_origin(&self, origin: &str) -> bool {
        let origin = origin.trim().trim_end_matches('/');
        origin_is_loopback(origin) || self.allowed_origins.iter().any(|own| own == origin)
    }

    /// The normalized allowlist of browser origins, exactly as
    /// [`super::middleware::cors_layer`] echoes them — never `*`.
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }
}

/// Whether a parsed host names this machine: the name `localhost` or a
/// loopback IP. `0.0.0.0` and `::` are deliberately not loopback: a browser
/// that resolves a name to them ("0.0.0.0 Day") would otherwise reach this
/// host as if it were loopback.
#[expect(
    clippy::needless_pass_by_value,
    reason = "mirrors the `Option<Host<&str>>` that `Url::host()` returns, so call sites pass `parsed.host()` unchanged"
)]
fn is_loopback_host(host: Option<url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether an authority (a `Host` header or an HTTP/2 authority) names this
/// machine. It is parsed as the authority of an `http` URL, so userinfo,
/// path, query and fragment smuggling are refused by the parser instead of
/// by hand-rolled splitting.
fn is_loopback_authority(host: &str) -> bool {
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(&format!("http://{host}")) else {
        return false;
    };
    parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && is_loopback_host(parsed.host())
}

/// Whether an origin is this machine: an `http`/`https` origin with no
/// userinfo, path, query or fragment, whose host is loopback.
fn origin_is_loopback(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && is_loopback_host(parsed.host())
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

    #[test]
    fn loopback_authorities_are_parsed_and_smuggling_is_refused() {
        for host in [
            "127.0.0.1:8080",
            "localhost:5173",
            "LOCALHOST:5173",
            "[::1]:5173",
            "[0:0:0:0:0:0:0:1]:5173",
        ] {
            assert!(is_loopback_authority(host), "`{host}` is this host");
        }
        for host in [
            "",
            "evil.example.com",
            "0.0.0.0:8080",
            "[::]:8080",
            "localhost@evil.com",
            "user:pass@localhost:5173",
            "localhost/evil",
            "localhost:5173/evil",
            "localhost:5173?query",
            "localhost:5173#fragment",
            "local host",
            "localhost :5173",
        ] {
            assert!(!is_loopback_authority(host), "`{host}` is not this host");
        }
    }

    #[test]
    fn loopback_origins_are_parsed_and_smuggling_is_refused() {
        for origin in [
            "http://localhost:5173",
            "http://localhost:5173/",
            "https://127.0.0.1:8080",
            "http://[::1]:5173",
            "http://[0:0:0:0:0:0:0:1]:5173",
        ] {
            assert!(origin_is_loopback(origin), "`{origin}` is this host");
        }
        for origin in [
            "http://localhost@evil.com",
            "http://evil.com@localhost",
            "http://user:pass@localhost:5173",
            "http://localhost:5173/evil",
            "http://0.0.0.0:5173",
            "http://[::]:5173",
            "http://localhost:5173?query",
            "http://localhost:5173#fragment",
            "ftp://localhost:5173",
            "localhost:5173",
            "not a url",
        ] {
            assert!(
                !origin_is_loopback(origin),
                "`{origin}` may not call this host"
            );
        }
    }
}
