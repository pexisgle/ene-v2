//! Opens a host with its address and Bearer token: plain HTTP on this machine,
//! HTTPS anywhere else.

use connectrpc::{
    ConnectError,
    client::{ClientConfig, HttpClient},
};
use http::header::{AUTHORIZATION, HeaderValue};
use rustls_platform_verifier::ConfigVerifierExt as _;
use url::Url;

/// Opens a host. Its credentials never follow a redirect.
pub fn connect(endpoint: &str, token: &str) -> Result<(HttpClient, ClientConfig), ConnectError> {
    // One message for every rejected address or token, so the error never says
    // which of the two was wrong.
    let invalid = || ConnectError::invalid_argument("invalid API endpoint or Bearer token");
    let endpoint = host_url(endpoint).ok_or_else(invalid)?;
    let bearer = bearer(token).ok_or_else(invalid)?;
    let transport = if endpoint.scheme() == "https" {
        let tls = connectrpc::rustls::ClientConfig::with_platform_verifier().map_err(|_| {
            ConnectError::internal("could not initialize platform certificate verification")
        })?;
        HttpClient::with_tls(std::sync::Arc::new(tls))
    } else {
        // The contract puts the full-duplex voice stream on HTTP/2
        // (docs/architecture.md), and the host's plain listener accepts h2c
        // prior knowledge. `plaintext()` would negotiate HTTP/1.1, which may
        // buffer that stream until the input ends.
        HttpClient::plaintext_http2_only()
    };
    let endpoint = endpoint.as_str().parse().map_err(|_| invalid())?;
    let config = ClientConfig::new(endpoint).with_default_header(AUTHORIZATION, bearer);
    Ok((transport, config))
}

/// Whether `endpoint` is the address of a host on another machine.
pub fn is_remote_endpoint(endpoint: &str) -> bool {
    host_url(endpoint).is_some_and(|url| url.scheme() == "https")
}

/// The address a host answers on: `/rpc` and nothing after it, without
/// embedded credentials, encrypted unless it is a literal loopback address. A
/// name such as `localhost` could resolve to another machine.
fn host_url(text: &str) -> Option<Url> {
    Url::parse(text).ok().filter(|url| {
        ene_core::net::safe_http_url(url)
            && (url.scheme() == "https"
                || (url.domain().is_none() && ene_core::net::is_loopback(url)))
            && url.path() == "/rpc"
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn bearer(token: &str) -> Option<HeaderValue> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    bearer.set_sensitive(true);
    Some(bearer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsafe_address_is_never_opened() {
        for endpoint in [
            "http://remote/rpc",
            "http://10.0.0.5/rpc",
            "http://localhost/rpc",
            "http://127.0.0.1/rpc?token=secret",
            "http://127.0.0.1/rpc#secret",
            "http://127.0.0.1/wrong",
            "http://user@127.0.0.1/rpc",
            "http://user:secret@127.0.0.1/rpc",
            "http://127.0.0.1:65536/rpc",
            "http://127.0.0.1:invalid/rpc",
            "http://[::1]evil:80/rpc",
            "http://[::1]evil/rpc",
            "https://ene.example.com/wrong",
            "https://ene.example.com/",
            "https://user@ene.example.com/rpc",
            "https://user:pass@ene.example.com/rpc",
            "https://ene.example.com/rpc?token=secret",
            "https://ene.example.com/rpc#frag",
            "https://169.254.169.254/rpc",
            "https://[fe80::1]/rpc",
            "https://0.0.0.0/rpc",
            "https://[::]/rpc",
            "https://metadata.google.internal/rpc",
            "https://metadata.google.internal./rpc",
            "https://./rpc",
            "https://[::ffff:169.254.169.254]/rpc",
            "https://255.255.255.255/rpc",
            "file:///rpc",
        ] {
            assert!(connect(endpoint, "credential").is_err(), "{endpoint}");
            assert!(!is_remote_endpoint(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn a_host_is_opened_without_showing_its_token() {
        for (endpoint, remote) in [
            ("http://127.0.0.1:1234/rpc", false),
            ("http://[::1]:1234/rpc", false),
            ("https://ene.example.com/rpc", true),
            ("https://ene.tailnet.ts.net:8443/rpc", true),
        ] {
            assert_eq!(is_remote_endpoint(endpoint), remote, "{endpoint}");
            let (_, config) = connect(endpoint, "credential").unwrap();
            assert!(!format!("{config:?}").contains("credential"));
            for token in ["", "secret\r\nother", "not a token", "日本語"] {
                assert!(connect(endpoint, token).is_err(), "{token:?}");
            }
        }
    }
}
