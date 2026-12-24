//! What the tests of several modules need.

use crate::{
    config::{Config, Provider},
    search::Client,
};
use anyhow::Result;

/// Serves `router` until the test ends, and names where.
pub(crate) async fn serve(router: axum::Router) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok(base)
}

/// A client for a provider at an endpoint with an optional key.
pub(crate) fn client(provider: Provider, endpoint: &str, key: Option<&str>) -> Result<Client> {
    let config = Config {
        provider,
        endpoint: endpoint.parse()?,
        api_key: key.map(str::to_owned),
    };
    Client::new(config).map_err(anyhow::Error::msg)
}
