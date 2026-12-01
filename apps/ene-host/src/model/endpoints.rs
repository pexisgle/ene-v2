use super::{Connection, ProviderId, ProviderKind, Result, google_publisher, invalid, store};

pub(crate) fn is_sakura(connection: &Connection) -> bool {
    connection.kind == ProviderKind::OpenaiCompatible
        && (connection.adapter == "sakura"
            || crate::voicevox::is_sakura_endpoint(&connection.endpoint))
}

pub(crate) fn receiver(connection: &Connection) -> Result<String> {
    let effective_receiver = if connection.kind == ProviderKind::Native
        && connection.adapter == ene_domain::agent_platform::ADAPTER
    {
        Some(google_publisher(connection)?)
    } else {
        None
    };
    let mut env: Vec<(&str, &str)> = connection
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env.sort_unstable();
    let mut headers: Vec<(&str, &str)> = connection
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    headers.sort_unstable();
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
        env,
        headers,
        effective_receiver,
    ))
}

pub(crate) fn check_endpoint(endpoint: &str) -> Result<url::Url> {
    let url = url::Url::parse(endpoint)
        .ok()
        .filter(ene_core::policy::safe_url)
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
    let canonical = match adapter {
        "gemini" => "gcp.gemini",
        other => other,
    };
    ProviderId::catalog(canonical)
        .filter(|provider| provider.config("").is_some())
        .ok_or_else(|| invalid("unknown native provider"))
}
