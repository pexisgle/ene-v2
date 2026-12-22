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
    ene_core::net::service_url(endpoint)
        .ok_or_else(|| crate::error::reject(ene_rpc::ErrorReason::InvalidEndpoint))
}
