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
    let providers = clients.settings.list_providers(w::Empty::default()).await?;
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

pub(super) fn require_probe(
    reply: &w::ProbeResult,
) -> std::result::Result<(), connectrpc::ConnectError> {
    use connectrpc::ErrorCode;
    use w::probe_result::Status;
    let (code, message) = match reply.status.as_known() {
        Some(Status::Ok) => return Ok(()),
        Some(Status::Authentication) => (
            ErrorCode::Unauthenticated,
            "認証できませんでした。接続先の API キーを確認してください。",
        ),
        Some(Status::Access) => (
            ErrorCode::PermissionDenied,
            "アクセスを拒否されました。接続先で利用権限を確認してください。",
        ),
        Some(Status::Limit) => (
            ErrorCode::ResourceExhausted,
            "サービスの利用制限に達しました。利用枠や残高を確認してください。",
        ),
        Some(Status::Configuration) => (
            ErrorCode::FailedPrecondition,
            "設定を確認できませんでした。接続方式と、指定したモデルや話者を確認してください。",
        ),
        _ => (
            ErrorCode::Unavailable,
            "接続先が応答しません。URL とサービスの起動状態を確認してください。",
        ),
    };
    Err(connectrpc::ConnectError::new(code, message))
}
