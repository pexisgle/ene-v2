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

pub(super) async fn reload_audit(clients: &Clients, updates: &mpsc::Sender<Update>) -> Result<()> {
    let audit = clients
        .settings
        .audit_history(w::AuditQuery {
            limit: 50,
            ..Default::default()
        })
        .await?
        .into_owned();
    updates.send(Update::Audit(audit.items)).await?;
    Ok(())
}

pub(super) async fn setup_search(
    clients: &Clients,
    connection: w::Connection,
    secret: Option<String>,
) -> Result<()> {
    let saved = save_connection(clients, connection).await?;
    if let Some(secret) = secret.filter(|value| !value.trim().is_empty()) {
        save_credential(clients, &saved, secret).await?;
    }
    Ok(())
}

pub(super) async fn save_credentials(
    clients: &Clients,
    connections: Vec<w::Connection>,
    secret: &str,
) -> Result<()> {
    for connection in connections {
        save_credential(clients, &connection, secret.to_owned()).await?;
    }
    Ok(())
}

async fn save_credential(
    clients: &Clients,
    connection: &w::Connection,
    secret: String,
) -> Result<(), connectrpc::ConnectError> {
    clients
        .settings
        .set_credential(w::CredentialChange {
            mutation: mutation(connection.revision),
            connection_id: connection.id.clone(),
            secret: Some(secret),
            ..Default::default()
        })
        .await
        .map(drop)
}

/// Saves a provider connection with its optional secret, then reports the
/// models that connection offers.
pub(super) async fn setup_provider(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    connection: w::Connection,
    secret: Option<String>,
) -> Result<()> {
    let saved = save_connection(clients, connection).await?;
    if let Some(secret) = secret
        && let Err(error) = save_credential(clients, &saved, secret).await
    {
        reload(clients, updates).await?;
        return Err(error.into());
    }
    reload(clients, updates).await?;
    let models = match clients
        .settings
        .models(w::ModelListRequest {
            role: w::model_selection::Role::Dialogue.into(),
            id: saved.id.clone(),
            ..Default::default()
        })
        .await
    {
        Ok(models) => models.into_owned(),
        Err(error)
            if matches!(
                error.code,
                connectrpc::ErrorCode::Unauthenticated | connectrpc::ErrorCode::ResourceExhausted
            ) =>
        {
            return Err(error.into());
        }
        Err(_) => return Ok(()),
    };
    updates
        .send(Update::Models {
            connection: saved.id,
            role: w::model_selection::Role::Dialogue,
            revision: models.connection_revision,
            ids: models.ids,
        })
        .await?;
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

/// Writes a connection, creating it when it still has no revision.
pub(super) async fn save_connection(
    clients: &Clients,
    connection: w::Connection,
) -> Result<w::Connection> {
    Ok(clients
        .settings
        .put_connection(w::ConnectionChange {
            mutation: mutation(connection.revision),
            connection: Some(connection).into(),
            ..Default::default()
        })
        .await?
        .into_owned())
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

pub(super) async fn setup_voice(
    clients: &Clients,
    companion_id: &str,
    style: String,
    preset: w::ProviderPreset,
) -> Result<()> {
    let settings = clients
        .settings
        .get(w::Empty::default())
        .await?
        .into_owned();
    let mut saved = settings
        .connections
        .into_iter()
        .find(|entry| {
            entry.kind == preset.kind
                && entry.plugin_id == preset.plugin_id
                && entry.entrypoint == preset.entrypoint
                && entry.endpoint.trim_end_matches('/') == preset.endpoint.trim_end_matches('/')
        })
        .unwrap_or_else(|| w::Connection {
            plugin_id: preset.plugin_id,
            entrypoint: preset.entrypoint,
            name: preset.label,
            kind: preset.kind,
            endpoint: preset.endpoint,
            adapter: preset.adapter,
            options_json: preset.options_json,
            ..Default::default()
        });
    if !saved.enabled {
        saved.enabled = true;
        saved = save_connection(clients, saved).await?;
    }
    let style = if style.is_empty() {
        clients
            .settings
            .models(w::ModelListRequest {
                id: saved.id.clone(),
                role: w::model_selection::Role::Synthesis.into(),
                ..Default::default()
            })
            .await?
            .into_owned()
            .ids
            .into_iter()
            .next()
            .context("no voices available")?
    } else {
        style
    };
    let selection = w::ModelSelection {
        role: w::model_selection::Role::Synthesis.into(),
        connection_id: saved.id.clone(),
        model: "voicevox".into(),
        ..Default::default()
    };
    let checked = clients
        .settings
        .probe(w::ProbeRequest {
            connection_id: saved.id,
            voice: style.clone(),
            model: Some(selection.clone()).into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    require_probe(&checked)?;
    let snapshot = clients
        .state
        .get_snapshot(w::Empty::default())
        .await?
        .into_owned();
    let mut companion = snapshot
        .companions
        .into_iter()
        .find(|item| item.id == companion_id)
        .context("companion unavailable")?;
    let mut character = snapshot
        .characters
        .into_iter()
        .find(|item| item.id == companion.character_id)
        .context("character unavailable")?;
    if character.voice != style {
        character.voice = style;
        clients
            .state
            .put_character(w::CharacterChange {
                mutation: mutation(character.revision),
                character: Some(character).into(),
                ..Default::default()
            })
            .await?;
    }
    if !companion.models.contains(&selection) {
        companion
            .models
            .retain(|entry| entry.role != selection.role);
        companion.models.push(selection);
        clients
            .state
            .put_companion(w::CompanionChange {
                mutation: mutation(companion.revision),
                companion: Some(companion).into(),
                ..Default::default()
            })
            .await?;
    }
    Ok(())
}
