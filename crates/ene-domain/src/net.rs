//! The loopback checks every network boundary enforces, in one place.
//!
//! A `Host` header, an `Origin`, and a provider endpoint each reach this
//! machine only through these functions, so the rules cannot drift apart
//! between the host guard and the kernel. Everything is parsed with the `url`
//! crate: userinfo, path, query and fragment smuggling are refused by the
//! parser instead of by hand-rolled splitting. `0.0.0.0` and `::` are
//! deliberately not loopback: a browser that resolves a name to them
//! ("0.0.0.0 Day") would otherwise reach this host as if it were loopback.

/// Whether a parsed host names this machine: the name `localhost` (any case)
/// or a loopback IP.
#[expect(
    clippy::needless_pass_by_value,
    reason = "mirrors the `Option<Host<&str>>` that `Url::host()` returns, so call sites pass `parsed.host()` unchanged"
)]
pub fn is_loopback_host(host: Option<url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether an authority (a `Host` header or an HTTP/2 authority) names this
/// machine. It is parsed as the authority of an `http` URL, so userinfo,
/// path, query and fragment smuggling are refused by the parser.
pub fn is_loopback_authority(host: &str) -> bool {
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
pub fn is_loopback_origin(origin: &str) -> bool {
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

/// Whether a provider endpoint stays on this machine: an `http`/`https` URL
/// with no userinfo whose host is loopback. Paths (`/v1`) and ports
/// (`:11434`) are allowed; userinfo smuggling (`http://127.0.0.1@evil.com`),
/// non-loopback hosts (`0.0.0.0`, `::`) and other schemes are refused.
pub fn is_loopback_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && is_loopback_host(parsed.host())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "127.0.0.1@evil.com",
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
            assert!(is_loopback_origin(origin), "`{origin}` is this host");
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
                !is_loopback_origin(origin),
                "`{origin}` may not call this host"
            );
        }
    }

    #[test]
    fn loopback_endpoints_allow_paths_and_ports_but_refuse_smuggling() {
        for endpoint in [
            "http://127.0.0.1:11434/v1",
            "http://LOCALHOST:11434/v1",
            "http://localhost:8080",
            "https://127.0.0.1:8080/v1",
            "http://[::1]:11434/v1",
            "http://[0:0:0:0:0:0:0:1]:9000",
            "  http://127.0.0.1:11434/v1  ",
        ] {
            assert!(
                is_loopback_endpoint(endpoint),
                "`{endpoint}` is this machine"
            );
        }
        for endpoint in [
            "http://127.0.0.1:11434@evil.com/v1",
            "http://localhost@evil.com/v1",
            "http://user:pass@127.0.0.1:11434/v1",
            "http://0.0.0.0:11434/v1",
            "http://[::]:11434/v1",
            "http://192.168.1.9:8080/v1",
            "http://localhost.evil.example/v1",
            "ftp://localhost/v1",
            "127.0.0.1:11434",
            "not a url",
            "",
        ] {
            assert!(
                !is_loopback_endpoint(endpoint),
                "`{endpoint}` is not this machine"
            );
        }
    }
}
