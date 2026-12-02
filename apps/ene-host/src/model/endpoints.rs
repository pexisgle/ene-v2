use super::{Connection, ProviderId, ProviderKind, Result, agent_platform, invalid, store};

pub(crate) fn is_sakura(connection: &Connection) -> bool {
    connection.kind == ProviderKind::OpenaiCompatible
        && (connection.adapter == "sakura"
            || crate::voice::voicevox::is_sakura_endpoint(&connection.endpoint))
}

pub(crate) fn receiver(connection: &Connection) -> Result<String> {
    let effective_receiver = if connection.kind == ProviderKind::Native
        && connection.adapter == ene_core::agent_platform::ADAPTER
    {
        Some(agent_platform::publisher(connection)?)
    } else {
        None
    };
    store::fingerprint(&(
        &connection.id,
        connection.kind,
        &connection.adapter,
        &connection.endpoint,
        &connection.plugin_id,
        &connection.entrypoint,
        &connection.command,
        &connection.args,
        &connection.cwd,
        &connection.secret_env_var,
        &connection.auth_header,
        &connection.env,
        &connection.headers,
        effective_receiver,
    ))
}

pub(crate) fn check_endpoint(endpoint: &str) -> Result<url::Url> {
    let url = url::Url::parse(endpoint)
        .ok()
        .filter(ene_core::net::safe_http_url)
        .ok_or_else(|| invalid("invalid provider endpoint"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    if !(url.scheme() == "https" || loopback) || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid("provider endpoint requires HTTPS or local HTTP"));
    }
    Ok(url)
}

pub(crate) fn native_provider(adapter: &str) -> Result<ProviderId> {
    ProviderId::catalog(adapter)
        .filter(|provider| provider.config("").is_some())
        .ok_or_else(|| invalid("unknown native provider"))
}
