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

/// Saves a provider connection with its optional secret, then reports the
/// models that connection offers.
pub(super) async fn setup_provider(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    connection: w::Connection,
    secret: Option<String>,
) -> Result<()> {
    let saved = save_connection(clients, connection).await?;
    if let Some(secret) = secret {
        let credential = clients
            .settings
            .set_credential(w::CredentialChange {
                mutation: mutation(saved.revision),
                connection_id: saved.id.clone(),
                secret: Some(secret),
                ..Default::default()
            })
            .await;
        if let Err(error) = credential {
            reload(clients, updates).await?;
            return Err(error.into());
        }
    }
    reload(clients, updates).await?;
    match clients
        .settings
        .models(w::Id {
            id: saved.id.clone(),
            ..Default::default()
        })
        .await
    {
        Ok(models) => {
            updates
                .send(Update::Models {
                    connection: Some(saved.id),
                    ids: models.into_owned().ids,
                })
                .await?;
        }
        Err(err)
            if err.code == connectrpc::ErrorCode::Unauthenticated
                || err.code == connectrpc::ErrorCode::ResourceExhausted =>
        {
            return Err(err.into());
        }
        Err(_) => {
            updates
                .send(Update::Models {
                    connection: Some(saved.id),
                    ids: Vec::new(),
                })
                .await?;
        }
    }
    Ok(())
}

/// Reports whether the host can reach the connection behind a model.
pub(super) async fn probe(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    query: w::ProbeRequest,
) -> Result<()> {
    let connection = query.connection_id.clone();
    let probed = clients.settings.probe(query).await;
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
    if connection.revision != 0 {
        clients
            .settings
            .put_connection(w::ConnectionChange {
                mutation: mutation(connection.revision),
                connection: Some(connection.clone()).into(),
                ..Default::default()
            })
            .await?;
        return Ok(connection);
    }
    Ok(clients
        .settings
        .put_connection(w::ConnectionChange {
            mutation: mutation(0),
            connection: Some(connection).into(),
            ..Default::default()
        })
        .await?
        .into_owned())
}
