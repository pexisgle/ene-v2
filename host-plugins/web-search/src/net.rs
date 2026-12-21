//! Outbound destination rules, ported so this plugin stays standalone and
//! does not depend on the host:
//!
//! - `safe_http_url` and `allowed_ip` mirror `ene_core::net`
//!   (crates/ene-core/src/net.rs),
//! - `check_endpoint` mirrors the host's `model::check_endpoint`
//!   (apps/ene-host/src/model/endpoints.rs),
//! - `client_builder` mirrors the guarded HTTP client every outbound host
//!   client shares (apps/ene-host/src/net.rs).
//!
//! Keep all of them in sync with their sources.

use std::net::{Ipv4Addr, Ipv6Addr};

const ALIBABA_METADATA: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
const AWS_IPV6_METADATA: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);

fn allowed_v4(ip: Ipv4Addr) -> bool {
    ip.octets()[0] != 0
        && ip != ALIBABA_METADATA
        && !(ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
}

fn allowed_v6(ip: Ipv6Addr) -> bool {
    !(ip.is_unicast_link_local() || ip.is_unspecified() || ip.is_multicast())
        && ip != AWS_IPV6_METADATA
        && (ip.is_loopback() || ip.to_ipv4().is_none_or(allowed_v4))
}

/// Whether a resolved address may be contacted. Applied after DNS so a public
/// name that resolves to a link-local or metadata address is refused too.
pub fn allowed_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => allowed_v4(ip),
        std::net::IpAddr::V6(ip) => allowed_v6(ip),
    }
}

/// Whether an outbound HTTP destination may be contacted: plain http(s)
/// without credentials, and not a link-local or cloud metadata address.
pub fn safe_http_url(url: &url::Url) -> bool {
    matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host() {
            Some(url::Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                !matches!(name, "" | "metadata.google.internal" | "metadata.azure.com")
                    && !name.ends_with(".metadata.google.internal")
            }
            Some(url::Host::Ipv4(ip)) => allowed_v4(ip),
            Some(url::Host::Ipv6(ip)) => allowed_v6(ip),
            None => false,
        }
}

/// The host's endpoint check: https required except loopback, and no
/// credentials, query or fragment in the URL.
pub fn check_endpoint(endpoint: &str) -> Option<url::Url> {
    let url = url::Url::parse(endpoint).ok().filter(safe_http_url)?;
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

/// Resolves through the system resolver and drops every address [`allowed_ip`]
/// refuses, failing when none remain.
#[derive(Clone, Copy, Debug, Default)]
struct SafeResolver;

impl reqwest::dns::Resolve for SafeResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let allowed: Vec<_> = resolved.filter(|addr| allowed_ip(addr.ip())).collect();
            if allowed.is_empty() {
                return Err(format!("{host} resolves only to refused addresses").into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A client builder with the transport guards the host's outbound clients
/// share: no redirects, no proxy, and resolved addresses checked.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(SafeResolver)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safe(text: &str) -> bool {
        url::Url::parse(text).is_ok_and(|url| safe_http_url(&url))
    }

    #[test]
    fn ordinary_and_loopback_destinations_are_allowed() {
        for url in [
            "https://example.com/",
            "http://127.0.0.1:11434/",
            "http://[::1]:11434/",
            "http://10.0.0.5/",
        ] {
            assert!(safe(url), "{url}");
        }
    }

    #[test]
    fn metadata_and_unroutable_destinations_are_rejected() {
        for url in [
            "http://169.254.169.254/",
            "http://0.1.2.3/",
            "http://100.100.100.200/latest/meta-data",
            "http://[::ffff:169.254.169.254]/",
            "http://[::169.254.169.254]/",
            "http://[::ffff:100.100.100.200]/",
            "http://[fd00:ec2::254]/",
            "http://metadata.google.internal./",
            "https://user@example.com/",
            "ftp://example.com/",
        ] {
            assert!(!safe(url), "{url}");
        }
    }

    #[test]
    fn endpoint_check_requires_https_except_loopback() {
        for endpoint in [
            "https://example.com/search",
            "http://127.0.0.1:8080/search",
            "http://localhost:8080/search",
            "http://[::1]:8080/search",
        ] {
            assert!(check_endpoint(endpoint).is_some(), "{endpoint}");
        }
        for endpoint in [
            "http://example.com/search",
            "https://example.com/search?q=x",
            "https://example.com/search#f",
            "https://user@example.com/search",
            "http://169.254.169.254/search",
        ] {
            assert!(check_endpoint(endpoint).is_none(), "{endpoint}");
        }
    }
}
