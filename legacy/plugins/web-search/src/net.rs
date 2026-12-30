//! Which addresses may be reached.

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
pub(crate) fn allowed_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => allowed_v4(ip),
        std::net::IpAddr::V6(ip) => allowed_v6(ip),
    }
}

/// Whether an outbound HTTP destination may be contacted: plain http(s) without
/// credentials, and not a link-local or cloud metadata address.
pub(crate) fn safe_http_url(url: &url::Url) -> bool {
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

/// Whether `url` names this machine.
pub(crate) fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    }
}

/// A service address a person entered: safe to contact, encrypted unless it is
/// on this machine, and without a query or fragment.
pub(crate) fn service_url(text: &str) -> Option<url::Url> {
    url::Url::parse(text).ok().filter(|url| {
        safe_http_url(url)
            && (url.scheme() == "https" || is_loopback(url))
            && url.query().is_none()
            && url.fragment().is_none()
    })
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
    fn resolved_addresses_follow_the_same_rules() {
        for ip in ["93.184.216.34", "127.0.0.1", "10.0.0.5", "::1"] {
            assert!(allowed_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "169.254.169.254",
            "100.100.100.200",
            "0.0.0.0",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
            "fe80::1",
        ] {
            assert!(!allowed_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_service_is_encrypted_unless_it_is_on_this_machine() {
        for (text, allowed) in [
            ("https://example.com/v1", true),
            ("http://localhost:8080/", true),
            ("http://[::1]:8080/", true),
            ("http://example.com/", false),
            ("https://example.com/?key=1", false),
            ("https://example.com/#part", false),
            ("not a url", false),
        ] {
            assert_eq!(service_url(text).is_some(), allowed, "{text}");
        }
    }
}
