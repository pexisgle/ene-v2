//! Owner Bearer authentication and strict loopback Host/Origin checks.

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response as HttpResponse,
};
use connectrpc::ConnectError;
use http::uri::Authority;
use subtle::ConstantTimeEq;

/// What the middleware compares a request against.
#[derive(Clone)]
pub(crate) struct Guard {
    token: String,
    /// Authorities trusted besides loopback, from `ENE_HOST_ALLOWED_HOSTS`.
    /// A tunnel forwards the public name in `Host`, so the operator names it.
    allowed: Vec<ValidatedAuthority>,
}

impl Guard {
    /// Builds the guard from the already-parsed `ENE_HOST_ALLOWED_HOSTS` value.
    pub(crate) fn with_allowed_hosts(token: String, allowed_hosts: &str) -> Self {
        Self {
            token,
            allowed: authority_list(allowed_hosts),
        }
    }
}

pub(super) async fn authenticate(
    State(guard): State<Guard>,
    request: Request,
    next: Next,
) -> HttpResponse {
    let allowed = request
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(guard.token.as_bytes())));
    // A browser Origin must be the host itself or a configured authority; Host
    // and the HTTP/2 authority are required where the protocol carries them,
    // and anything present must be loopback or explicitly trusted.
    let host_ok = host_allowed(request.headers(), request.uri().authority(), &guard.allowed);
    let origin_ok = single_origin(request.headers(), &guard.allowed);
    if !allowed || !host_ok || !origin_ok {
        return ConnectError::unauthenticated("owner credential required")
            .into_http_response(request.headers())
            .map(axum::body::Body::new);
    }
    next.run(request).await
}

/// Whether the destination a request names is this host's own.
fn host_allowed(
    headers: &http::HeaderMap,
    uri: Option<&Authority>,
    allowed: &[ValidatedAuthority],
) -> bool {
    destination(headers, uri).is_some_and(|host| own(&host, allowed))
}

/// Whether an authority is this host's own: this machine, or one the operator
/// named.
fn own(host: &ValidatedAuthority, allowed: &[ValidatedAuthority]) -> bool {
    host.is_loopback() || configured(host, allowed)
}

/// The destination a request names. HTTP/1.1 carries it in `Host`, HTTP/2 and
/// HTTP/3 in the protocol's authority. A request that carries both must agree, and
/// one that repeats `Host` names none.
fn destination(headers: &http::HeaderMap, uri: Option<&Authority>) -> Option<ValidatedAuthority> {
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let host = hosts.next();
    if hosts.next().is_some() {
        return None;
    }
    let host = host.map(|host| host.to_str().ok().and_then(authority));
    let uri = uri.map(|uri| authority(uri.as_str()));
    if host.is_some() && uri.is_some() && host != uri {
        return None;
    }
    host.or(uri).flatten()
}

/// One `Origin`, when the request has one: a repeated or conflicting value is
/// never trusted.
fn single_origin(headers: &http::HeaderMap, allowed: &[ValidatedAuthority]) -> bool {
    let mut values = headers.get_all(http::header::ORIGIN).iter();
    match values.next() {
        Some(header) => {
            values.next().is_none()
                && header
                    .to_str()
                    .is_ok_and(|value| origin_allowed(value, allowed))
        }
        None => true,
    }
}

/// The comma-separated authorities of `ENE_HOST_ALLOWED_HOSTS`, lowercased.
fn authority_list(value: &str) -> Vec<ValidatedAuthority> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| authority(&entry.to_ascii_lowercase()))
        .collect()
}

/// A `Host` or `Origin` authority the operator named: the host must match, and
/// the port too when the entry names one.
fn configured(host: &ValidatedAuthority, allowed: &[ValidatedAuthority]) -> bool {
    allowed.iter().any(|wanted| {
        host.0.host().eq_ignore_ascii_case(wanted.0.host())
            && wanted.0.port().is_none_or(|wanted| {
                host.0
                    .port()
                    .is_some_and(|port| wanted.as_str() == port.as_str())
            })
    })
}

/// An HTTP authority that is a host and at most a port. It may also carry
/// userinfo or a port that is no number, and ene trusts neither.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ValidatedAuthority(Authority);

impl ValidatedAuthority {
    fn is_loopback(&self) -> bool {
        url::Url::parse(&format!("http://{}", self.0))
            .is_ok_and(|url| ene_core::net::is_loopback(&url))
    }
}

fn authority(value: &str) -> Option<ValidatedAuthority> {
    let parsed: Authority = value.parse().ok()?;
    let port = parsed.port().map(|port| format!(":{}", port.as_str()));
    let trusted = format!("{}{}", parsed.host(), port.unwrap_or_default());
    (trusted == value).then_some(ValidatedAuthority(parsed))
}

/// Whether an `Origin` header names a page of this host's own: an http(s) URL
/// with no userinfo, path, query or fragment, whose authority is a loopback
/// address or one the operator named.
fn origin_allowed(value: &str, allowed: &[ValidatedAuthority]) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    // A URL normalises a default port away, so compare with the port the
    // scheme implies: an entry naming :443 still matches an https origin.
    let authority = match url.port_or_known_default() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    self::authority(&authority).is_some_and(|host| own(&host, allowed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_host(value: &str) -> bool {
        authority(value).is_some_and(|host| host.is_loopback())
    }

    fn hosts(values: &[&str]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for value in values {
            headers.append(
                http::header::HOST,
                http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    fn uri(value: &str) -> Authority {
        value.parse().unwrap()
    }

    /// Whether a request naming `host` in its Host headers and `authority` in
    /// its request line is let in.
    fn let_in(host: &[&str], authority: Option<&str>, allowed: &[ValidatedAuthority]) -> bool {
        let authority = authority.map(uri);
        host_allowed(&hosts(host), authority.as_ref(), allowed)
    }

    #[test]
    fn a_request_names_its_destination_in_host_or_authority() {
        let rows: &[(&[&str], Option<&str>, bool)] = &[
            // HTTP/1.1 carries the destination in `Host`.
            (&["127.0.0.1:1234"], None, true),
            (&["[::1]"], None, true),
            (&[], None, false),
            (&["example.com"], None, false),
            (&["localhost", "localhost"], None, false),
            // HTTP/2 and HTTP/3 carry it in the protocol's authority.
            (&[], Some("127.0.0.1:1234"), true),
            (&["localhost:1234"], Some("localhost:1234"), true),
            (&[], Some("example.com"), false),
            // Both spellings must agree when both are present.
            (&["localhost:1"], Some("localhost:2"), false),
            (&["localhost:1234"], Some("example.com:1234"), false),
            // A userinfo-bearing spelling is refused.
            (&["user@127.0.0.1"], None, false),
            (&[], Some("user@127.0.0.1"), false),
        ];
        for &(host, authority, expected) in rows {
            assert_eq!(
                let_in(host, authority, &[]),
                expected,
                "hosts {host:?}, authority {authority:?}"
            );
        }
        // An unreadable spelling is refused; its bytes cannot come from a &str.
        let mut unreadable = http::HeaderMap::new();
        unreadable.insert(
            http::header::HOST,
            http::HeaderValue::from_bytes(b"\xff").unwrap(),
        );
        assert!(!host_allowed(&unreadable, Some(&uri("127.0.0.1")), &[]));
    }

    #[test]
    fn a_configured_authority_is_trusted_besides_loopback() {
        let allowed = authority_list(" ene.example.com , Desk.TS.NET:443 ");
        assert_eq!(
            allowed
                .iter()
                .map(|host| host.0.as_str())
                .collect::<Vec<_>>(),
            ["ene.example.com", "desk.ts.net:443"]
        );
        let rows: &[(&[&str], Option<&str>, bool)] = &[
            // The tunnel forwards its public name; the operator named it.
            (&["ene.example.com"], None, true),
            (&["ene.example.com:8443"], None, true),
            (&["desk.ts.net:443"], None, true),
            // A named port is exact, and an unnamed host is not a wildcard.
            (&["desk.ts.net:8443"], None, false),
            (&["evil.example.com"], None, false),
            (&["127.0.0.1.evil.com"], None, false),
            // The same list gates the authority HTTP/2 carries.
            (&[], Some("ene.example.com:443"), true),
            // An entry that names a port does not match another one.
            (&[], Some("desk.ts.net:8443"), false),
            // Disagreeing spellings are refused even when both are named.
            (&["ene.example.com"], Some("desk.ts.net:443"), false),
        ];
        for &(host, authority, expected) in rows {
            assert_eq!(
                let_in(host, authority, &allowed),
                expected,
                "hosts {host:?}, authority {authority:?}"
            );
        }
        // Origins use the same list and keep the same shape rules.
        let origins: &[(&str, bool)] = &[
            // An entry with no port still matches a default-port origin.
            ("https://ene.example.com", true),
            ("https://desk.ts.net:443", true),
            ("https://evil.example.com", false),
            ("https://ene.example.com/path", false),
            ("https://ene.example.com?x=1", false),
        ];
        for &(origin, expected) in origins {
            assert_eq!(origin_allowed(origin, &allowed), expected, "{origin}");
        }
        // Nothing is trusted when the list is empty, whatever the listener.
        assert!(!let_in(&["ene.example.com"], None, &[]));
        assert!(!let_in(&[], Some("ene.example.com"), &[]));
        assert!(!origin_allowed("https://ene.example.com", &[]));
    }

    #[test]
    fn a_repeated_origin_is_refused() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::ORIGIN,
            http::HeaderValue::from_static("http://127.0.0.1:1234"),
        );
        assert!(single_origin(&headers, &[]));
        headers.append(
            http::header::ORIGIN,
            http::HeaderValue::from_static("http://127.0.0.1:1234"),
        );
        assert!(!single_origin(&headers, &[]));
        assert!(single_origin(&hosts(&["127.0.0.1"]), &[]));
    }

    #[test]
    fn an_authority_list_drops_entries_that_are_not_authorities() {
        for nothing in ["", " , ", "bad host,host@evil,/path"] {
            assert_eq!(authority_list(nothing), []);
        }
        assert_eq!(authority_list("Example.COM")[0].0.as_str(), "example.com");
    }

    #[test]
    fn an_authority_is_compared_as_it_is_written() {
        let allowed = authority_list("Example.COM:0443,[2001:db8::1]:443");
        assert!(let_in(&["EXAMPLE.com:0443"], None, &allowed));
        assert!(!let_in(&["example.com:443"], None, &allowed));
        assert!(!origin_allowed("https://example.com:0443", &allowed));
        assert!(origin_allowed("https://[2001:db8::1]", &allowed));
        for value in [
            "localhost:",
            "example.com:",
            "example.com:65536",
            "example.com:no",
            "user@example.com:0443",
            "[::1]evil",
        ] {
            assert!(authority(value).is_none(), "{value}");
            assert!(!let_in(&[value], None, &allowed), "{value}");
        }
        for host in ["127.0.0.2", "[0:0:0:0:0:0:0:1]", "LOCALHOST"] {
            assert!(let_in(&[host], None, &[]), "{host}");
            assert!(origin_allowed(&format!("http://{host}"), &[]), "{host}");
        }
    }

    #[test]
    fn only_loopback_authorities_and_origins_are_trusted() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:1234",
            "localhost",
            "localhost:1234",
            "[::1]",
            "[::1]:1234",
        ] {
            assert!(loopback_host(host), "{host}");
        }
        for host in [
            "example.com",
            "example.com:80",
            "0.0.0.0:80",
            "[2001:db8::1]",
            "localhost@evil.com",
            "127.0.0.1@evil.com",
            "localhost:notaport",
            "localhost:",
            "localhost:65536",
            "[::1]:",
            "[::1]:notaport",
            "[::1]evil:80",
            "[::1]evil",
            "user@localhost",
            "localhost?query",
            "localhost#fragment",
            "localhost/evil",
            "127.0.0.1.evil.com",
        ] {
            assert!(!loopback_host(host), "{host}");
        }
        for origin in [
            "http://127.0.0.1:1234",
            "http://localhost:1234",
            "https://[::1]:1234",
        ] {
            assert!(origin_allowed(origin, &[]), "{origin}");
        }
        for origin in [
            "https://example.com",
            "null",
            "http://0.0.0.0:80",
            "http://localhost@evil.com",
            "http://localhost:@evil.com",
            "http://127.0.0.1.evil.com",
            "http://127.0.0.1/path",
            "http://127.0.0.1?x=1",
            "http://user:pass@127.0.0.1",
            "ftp://127.0.0.1",
        ] {
            assert!(!origin_allowed(origin, &[]), "{origin}");
        }
    }
}
