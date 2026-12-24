//! Outbound HTTP clients that refuse link-local and metadata addresses after
//! DNS resolution, so a public name rebound to such an address is not reached.
//!
//! [`ene_core::net::safe_http_url`] checks the URL a caller supplies; this
//! resolver applies the same address rules to whatever the name resolves to.

use anyhow::Result;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::SocketAddr;

/// Resolves through the system resolver and drops every address
/// [`ene_core::net::allowed_ip`] refuses, failing when none remain.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SafeResolver;

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let allowed = filter(resolved);
            if allowed.is_empty() {
                return Err(format!("{host} resolves only to refused addresses").into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

fn filter(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|addr| ene_core::net::allowed_ip(addr.ip()))
        .collect()
}

/// The body of an answer, read whole, up to `limit` bytes.
pub(crate) async fn bounded_body(
    response: reqwest::Response,
    limit: usize,
) -> Result<bytes::Bytes> {
    use http_body_util::{BodyExt as _, LengthLimitError, Limited};
    let body = Limited::new(reqwest::Body::from(response), limit)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<LengthLimitError>() {
                anyhow::anyhow!("response body exceeds limit")
            } else {
                anyhow::anyhow!("response body could not be read")
            }
        })?;
    Ok(body.to_bytes())
}

/// A client builder with the transport guards every outbound host client
/// shares: no redirects, no proxy, and resolved addresses checked.
pub(crate) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(SafeResolver)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body read whole may reach the limit it was given but never exceed it.
    #[tokio::test]
    async fn a_bounded_body_may_reach_the_limit_but_never_exceed_it() -> Result<()> {
        let response = || {
            let chunks = ["ab", "cd"]
                .map(|text| Ok::<_, std::io::Error>(bytes::Bytes::from_static(text.as_bytes())));
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(
                futures_util::stream::iter(chunks),
            )))
        };
        assert_eq!(bounded_body(response(), 4).await?, "abcd");
        assert!(bounded_body(response(), 3).await.is_err());
        Ok(())
    }

    #[test]
    fn metadata_addresses_are_dropped_from_a_resolution() {
        let addrs: Vec<SocketAddr> = ["169.254.169.254:0", "93.184.216.34:0", "[fd00:ec2::254]:0"]
            .iter()
            .map(|addr| addr.parse().unwrap())
            .collect();
        assert_eq!(filter(addrs), vec!["93.184.216.34:0".parse().unwrap()]);
    }

    #[tokio::test]
    async fn loopback_names_still_resolve() {
        let name: Name = "localhost".parse().unwrap();
        let loopback: Vec<bool> = SafeResolver
            .resolve(name)
            .await
            .unwrap()
            .map(|addr| addr.ip().is_loopback())
            .collect();
        assert!(matches!(loopback.as_slice(), [true, ..]));
        assert!(loopback.iter().all(|&is| is));
    }
}
