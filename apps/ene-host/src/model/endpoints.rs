use super::{Connection, Result, store};

pub(crate) fn receiver(connection: &Connection) -> Result<String> {
    store::fingerprint(&(
        &connection.id,
        connection.kind,
        &connection.adapter,
        &connection.endpoint,
        &connection.plugin_id,
        &connection.provider,
        &connection.command,
        &connection.args,
        &connection.cwd,
        &connection.secret_env_var,
        &connection.auth_header,
        &connection.env,
        &connection.headers,
    ))
}

pub(crate) fn check_endpoint(endpoint: &str) -> Result<url::Url> {
    let url = url::Url::parse(endpoint)
        .ok()
        .filter(ene_core::net::safe_http_url)
        .ok_or_else(|| crate::error::reject(ene_rpc::ErrorReason::InvalidEndpoint))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    if !(url.scheme() == "https" || loopback) || url.query().is_some() || url.fragment().is_some() {
        return Err(crate::error::reject(ene_rpc::ErrorReason::InvalidEndpoint));
    }
    Ok(url)
}
