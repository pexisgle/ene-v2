//! Validated plaintext (loopback) and TLS (remote) Bearer configuration for
//! the generated `ene-rpc` clients.
use connectrpc::{
    ConnectError,
    client::{ClientConfig, HttpClient},
};
use http::header::{AUTHORIZATION, HeaderValue};
#[cfg(feature = "client-tls")]
use rustls_platform_verifier::ConfigVerifierExt;
use url::Url;

fn parse_bearer(token: &str) -> Result<HeaderValue, ConnectError> {
    if token.is_empty() || token.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return Err(ConnectError::invalid_argument(
            "invalid API endpoint or Bearer token",
        ));
    }
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token))
        .map_err(|_| ConnectError::invalid_argument("invalid API endpoint or Bearer token"))?;
    bearer.set_sensitive(true);
    Ok(bearer)
}

fn build_client_config(endpoint: &Url, bearer: HeaderValue) -> Result<ClientConfig, ConnectError> {
    Ok(ClientConfig::new(
        endpoint
            .as_str()
            .parse()
            .map_err(|_| ConnectError::invalid_argument("invalid API endpoint or Bearer token"))?,
    )
    .with_default_header(AUTHORIZATION, bearer))
}

/// HTTP on a literal loopback address, and nothing else. Credentials never
/// follow redirects.
pub fn connect(endpoint: &str, token: &str) -> Result<(HttpClient, ClientConfig), ConnectError> {
    let endpoint = Url::parse(endpoint)
        .map_err(|_| ConnectError::invalid_argument("invalid API endpoint or Bearer token"))?;
    let loopback = match endpoint.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if endpoint.scheme() != "http"
        || !loopback
        || endpoint.path() != "/rpc"
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(ConnectError::invalid_argument(
            "invalid API endpoint or Bearer token",
        ));
    }
    let bearer = parse_bearer(token)?;
    // The contract puts the full-duplex voice stream on HTTP/2
    // (docs/architecture.md), and the host's plain listener accepts h2c prior
    // knowledge. `plaintext()` would negotiate HTTP/1.1, which the contract
    // does not name for that path and which a proxy may buffer until the
    // input ends.
    let transport = HttpClient::plaintext_http2_only();
    let config = build_client_config(&endpoint, bearer)?;
    Ok((transport, config))
}

/// Validates a remote host endpoint. Remote connections MUST use HTTPS on `/rpc`,
/// carry no embedded credentials/query/fragment, and must not target unspecified
/// or cloud-metadata addresses.
#[cfg(feature = "client-tls")]
pub fn validate_remote_endpoint(endpoint: &str) -> Result<Url, ConnectError> {
    let parsed = Url::parse(endpoint)
        .map_err(|_| ConnectError::invalid_argument("invalid remote API endpoint"))?;
    if parsed.scheme() != "https"
        || !ene_core::net::safe_http_url(&parsed)
        || parsed.path() != "/rpc"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ConnectError::invalid_argument(
            "invalid remote API endpoint",
        ));
    }
    Ok(parsed)
}

/// HTTPS + Bearer client for connecting to an explicitly configured remote
/// `ene-host` ingress (e.g. Tailscale Serve, Cloudflare Tunnel, or TLS reverse proxy).
#[cfg(feature = "client-tls")]
pub fn connect_remote(
    endpoint: &str,
    token: &str,
) -> Result<(HttpClient, ClientConfig), ConnectError> {
    let parsed = validate_remote_endpoint(endpoint)?;
    let bearer = parse_bearer(token)?;
    let tls = connectrpc::rustls::ClientConfig::with_platform_verifier().map_err(|_| {
        ConnectError::internal("could not initialize platform certificate verification")
    })?;
    let transport = HttpClient::with_tls(std::sync::Arc::new(tls));
    let config = build_client_config(&parsed, bearer)?;
    Ok((transport, config))
}

#[cfg(test)]
mod tests {
    use super::connect;

    #[test]
    fn endpoints_and_tokens_reject_unsafe_connections() {
        for endpoint in [
            "https://127.0.0.1:1234/rpc",
            "http://remote/rpc",
            "http://localhost/rpc",
            "http://127.0.0.1/rpc?token=secret",
            "https://user@remote/rpc",
            "https://remote/rpc#secret",
            "file:///rpc",
            "http://127.0.0.1/wrong",
            "http://127.0.0.1/v1",
            "http://127.0.0.1/rpc#secret",
            "http://user@127.0.0.1/rpc",
            "http://user:secret@127.0.0.1/rpc",
            "http://127.0.0.1:65536/rpc",
            "http://127.0.0.1:invalid/rpc",
            "http://[::1]evil:80/rpc",
            "http://[::1]evil/rpc",
        ] {
            assert!(connect(endpoint, "credential").is_err());
        }
        for token in ["", "secret\r\nother", "not a token", "日本語"] {
            assert!(connect("http://127.0.0.1:1234/rpc", token).is_err());
        }
        for endpoint in ["http://127.0.0.1:1234/rpc", "http://[::1]:1234/rpc"] {
            let (_, config) = connect(endpoint, "credential").unwrap();
            assert!(!format!("{config:?}").contains("credential"));
        }
    }

    #[cfg(feature = "client-tls")]
    #[test]
    fn t20_remote_tls_endpoint_validation_enforces_https_and_rejects_plaintext() {
        use super::{connect_remote, validate_remote_endpoint};

        for rejected in [
            "http://ene.example.com/rpc",
            "http://127.0.0.1:8080/rpc",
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
            assert!(
                validate_remote_endpoint(rejected).is_err(),
                "must reject {rejected}"
            );
            assert!(
                connect_remote(rejected, "remote-token").is_err(),
                "connect_remote must reject {rejected}"
            );
        }

        for bad_token in ["", "bad\r\nheader", "with space", "日本語"] {
            assert!(connect_remote("https://ene.example.com/rpc", bad_token).is_err());
        }

        for accepted in [
            "https://ene.example.com/rpc",
            "https://ene.tailnet.ts.net:8443/rpc",
        ] {
            let (_, config) = connect_remote(accepted, "super-secret-remote-token").unwrap();
            assert!(!format!("{config:?}").contains("super-secret-remote-token"));
        }
    }
}
