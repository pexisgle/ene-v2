//! Provider, model and credential settings round-trips.
//!
//! The dispatcher in `actions` routes every settings action here; each one is
//! one host round-trip plus the update it reports back.

use super::*;

/// Re-reads the settings the studio renders from the host.
pub(super) async fn reload(clients: &Clients, updates: &mpsc::Sender<Update>) -> Result<()> {
    updates
        .send(Update::Settings(
            clients
                .settings
                .get(w::Empty::default())
                .await?
                .into_owned(),
        ))
        .await?;
    Ok(())
}

pub(super) async fn reload_providers(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
) -> Result<()> {
    let providers = clients.providers.list(w::Empty::default()).await?;
    updates
        .send(Update::Providers(providers.into_owned()))
        .await?;
    Ok(())
}

pub(super) async fn setup_search(
    clients: &Clients,
    connection: w::Connection,
    secret: Option<String>,
) -> Result<()> {
    let secret = secret.filter(|value| !value.trim().is_empty());
    save(clients, connection, secret).await?;
    Ok(())
}

/// Reports whether the host can reach the connection behind a model.
pub(super) async fn probe(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    query: w::ProbeRequest,
) -> Result<()> {
    let response = clients.settings.probe(query).await?;
    reload(clients, updates).await?;
    require_probe(&response.into_owned())?;
    updates
        .send(Update::Notice("接続を確認しました。".into()))
        .await?;
    Ok(())
}

/// Writes a connection together with its new key, when there is one; an
/// empty key removes the stored one.
pub(super) async fn save(
    clients: &Clients,
    connection: w::Connection,
    secret: Option<String>,
) -> Result<w::Connection> {
    let change = w::ConnectionChange {
        connection: connection.into(),
        secret,
        ..Default::default()
    };
    Ok(clients.settings.put_connection(change).await?.into_owned())
}

/// Turns a failed probe into the refusal the toast explains, with the same
/// reasons a provider call that fails elsewhere carries.
pub(super) fn require_probe(
    reply: &w::ProbeResult,
) -> std::result::Result<(), connectrpc::ConnectError> {
    use w::ErrorReason as Reason;
    use w::probe_result::Status;
    let reason = match reply.status.as_known() {
        Some(Status::Ok) => return Ok(()),
        Some(Status::Authentication) => Reason::ProviderRejectedCredentials,
        Some(Status::Access) => Reason::ProviderDenied,
        Some(Status::Limit) => Reason::ProviderRateLimited,
        Some(Status::Configuration) => Reason::ProviderRejectedRequest,
        _ => Reason::ProviderUnavailable,
    };
    let detail = w::ErrorDetail {
        reason: reason.into(),
        ..Default::default()
    };
    Err(
        connectrpc::ConnectError::unavailable("probe failed").with_detail(
            connectrpc::ErrorDetail::from_message(w::ERROR_DETAIL, &detail),
        ),
    )
}
