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
    let ids = match clients
        .settings
        .models(w::Id {
            id: saved.id.clone(),
            ..Default::default()
        })
        .await
    {
        Ok(models) => models.into_owned().ids,
        Err(error)
            if matches!(
                error.code,
                connectrpc::ErrorCode::Unauthenticated | connectrpc::ErrorCode::ResourceExhausted
            ) =>
        {
            return Err(error.into());
        }
        Err(_) => Vec::new(),
    };
    updates
        .send(Update::Models {
            connection: saved.id,
            ids,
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
    let connection = query.connection_id.clone();
    let probed = clients
        .settings
        .probe(query)
        .await
        .and_then(|response| require_probe(&response.into_owned()));
    let result = match &probed {
        Ok(_) => Ok(()),
        Err(error) => Err(error
            .message
            .clone()
            .unwrap_or_else(|| "接続を確認できませんでした。".to_owned())),
    };
    updates.send(Update::Probe { connection, result }).await?;
    probed?;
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
    use w::probe_result::Status;
    let code = match reply.status.as_known() {
        Some(Status::Ok) => return Ok(()),
        Some(Status::Authentication) => connectrpc::ErrorCode::Unauthenticated,
        Some(Status::Access) => connectrpc::ErrorCode::PermissionDenied,
        Some(Status::Limit) => connectrpc::ErrorCode::ResourceExhausted,
        Some(Status::Configuration) => connectrpc::ErrorCode::FailedPrecondition,
        _ => connectrpc::ErrorCode::Unavailable,
    };
    Err(connectrpc::ConnectError::new(code, reply.message.clone()))
}

pub(super) async fn setup_voice(
    clients: &Clients,
    companion_id: &str,
    style: String,
) -> Result<()> {
    let preset = crate::provider_choices::VOICEVOX;
    let settings = clients
        .settings
        .get(w::Empty::default())
        .await?
        .into_owned();
    let connection = settings.connections.into_iter().find(|entry| {
        entry.kind == w::ProviderKind::Voicevox
            && entry.endpoint.trim_end_matches('/') == preset.endpoint
    });
    let saved = match connection {
        Some(saved) if saved.enabled => saved,
        Some(saved) => {
            save_connection(
                clients,
                w::Connection {
                    enabled: true,
                    ..saved
                },
            )
            .await?
        }
        None => {
            save_connection(
                clients,
                w::Connection {
                    name: preset.label.into(),
                    kind: preset.kind.into(),
                    endpoint: preset.endpoint.into(),
                    enabled: true,
                    send_data: vec!["読み上げる文章".into()],
                    ..Default::default()
                },
            )
            .await?
        }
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
