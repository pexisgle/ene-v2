use super::connection::save_remote_host;
use super::settings::{probe, reload, reload_providers, setup_search, setup_voice};
use super::*;

pub(super) async fn call(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: Action,
    path: &Path,
) -> Result<()> {
    match action {
        Action::PutConnection(..)
        | Action::DeleteConnection(_)
        | Action::Credential(_)
        | Action::Policy(_)
        | Action::PutRule(_)
        | Action::DeleteRule(_)
        | Action::PutPlugin(_)
        | Action::DeletePlugin(_) => call_write(clients, updates, action).await,
        Action::Stop(_)
        | Action::StopWork(_)
        | Action::Answer(_)
        | Action::DeviceCapabilities(_)
        | Action::PutCharacter(_)
        | Action::DeleteCharacter(_)
        | Action::PutCompanion(_)
        | Action::DeleteCompanion(_) => call_plain(clients, action).await,
        _ => call_custom(clients, updates, action, path).await,
    }
}

async fn call_write(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: Action,
) -> Result<()> {
    match action {
        Action::PutConnection(query, secret) => {
            let key = query.connection.id.clone();
            let result = clients
                .settings
                .put_connection(query)
                .await
                .map(|reply| reply.into_owned().id);
            updates
                .send(Update::ConnectionWrite {
                    key,
                    saved_id: result.as_ref().ok().cloned(),
                })
                .await?;
            let connection_id = result?;
            if let Some(secret) = secret {
                let change = w::CredentialChange {
                    connection_id,
                    secret: Some(secret),
                    ..Default::default()
                };
                if let Err(error) = clients.settings.set_credential(change).await {
                    // The connection is saved; show it before reporting the key.
                    reload(clients, updates).await?;
                    return Err(error.into());
                }
            }
        }
        Action::DeleteConnection(query) => {
            clients.settings.delete_connection(query).await.map(drop)?;
        }
        Action::Credential(query) => clients.settings.set_credential(query).await.map(drop)?,
        Action::Policy(query) => clients.settings.put_policy(query).await.map(drop)?,
        Action::PutRule(query) => clients.settings.put_rule(query).await.map(drop)?,
        Action::DeleteRule(query) => clients.settings.delete_rule(query).await.map(drop)?,
        Action::PutPlugin(query) => {
            clients.settings.put_plugin(query).await?;
            reload_providers(clients, updates).await?;
        }
        Action::DeletePlugin(query) => {
            clients.settings.delete_plugin(query).await?;
            reload_providers(clients, updates).await?;
        }
        _ => return Ok(()),
    }
    reload(clients, updates).await
}

async fn call_plain(clients: &Clients, action: Action) -> Result<()> {
    match action {
        Action::Stop(query) => clients.chat.stop(query).await.map(drop)?,
        Action::StopWork(query) => clients.work.stop(query).await.map(drop)?,
        Action::Answer(query) => clients.settings.answer(query).await.map(drop)?,
        Action::DeviceCapabilities(query) => {
            clients.device.set_capabilities(query).await.map(drop)?;
        }
        Action::PutCharacter(query) => clients.state.put_character(query).await.map(drop)?,
        Action::DeleteCharacter(query) => clients.state.delete_character(query).await.map(drop)?,
        Action::PutCompanion(query) => clients.state.put_companion(query).await.map(drop)?,
        Action::DeleteCompanion(query) => clients.state.delete_companion(query).await.map(drop)?,
        _ => {}
    }
    Ok(())
}

async fn call_custom(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: Action,
    path: &Path,
) -> Result<()> {
    match action {
        Action::Settings
        | Action::SetupVoice { .. }
        | Action::SetupSearch { .. }
        | Action::SetupModel(..) => call_setup(clients, updates, action).await,
        Action::Probe(query) => probe(clients, updates, query).await,
        Action::Models(id, role) => fetch_models(clients, updates, id, role).await,
        Action::McpTools(id) => fetch_mcp_tools(clients, updates, id).await,
        Action::History(companion, before) => history(clients, updates, companion, before).await,
        Action::Send(query) => send_message(clients, updates, query).await,
        Action::Preview(id, query) => {
            let preview = clients
                .state
                .preview(query)
                .await
                .map(|reply| reply.into_owned().text);
            updates.send(Update::PreviewReply(id, preview)).await?;
            Ok(())
        }
        Action::Import(path) => import(clients, path).await,
        Action::Export(request, path) => export(clients, updates, request, path).await,
        Action::Speak(companion, text) => speak(clients, companion, text).await,
        Action::RemoteHost(target) => {
            let saved = save_remote_host(path, target).await?;
            updates.send(Update::RemoteHost(saved)).await?;
            Ok(())
        }
        Action::Local(local) => super::local_runtime::run(clients, updates, local).await,
        _ => anyhow::bail!("connection action routed to an RPC worker"),
    }
}

async fn call_setup(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: Action,
) -> Result<()> {
    match action {
        Action::Settings => {
            reload(clients, updates).await?;
            reload_providers(clients, updates).await
        }
        Action::SetupVoice {
            companion,
            style,
            preset,
        } => {
            setup_voice(clients, &companion, style, preset).await?;
            reload(clients, updates).await
        }
        Action::SetupSearch { connection, secret } => {
            setup_search(clients, connection, secret).await?;
            reload(clients, updates).await
        }
        Action::SetupModel(companion, model) => setup_model(clients, companion, model).await,
        _ => Ok(()),
    }
}

async fn fetch_models(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    id: String,
    role: w::model_selection::Role,
) -> Result<()> {
    let models = clients
        .settings
        .models(w::ModelListRequest {
            role: role.into(),
            id: id.clone(),
            ..Default::default()
        })
        .await?
        .into_owned();
    updates
        .send(Update::Models {
            connection: id,
            revision: models.connection_revision,
            role,
            ids: models.ids,
        })
        .await?;
    Ok(())
}

async fn fetch_mcp_tools(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    id: String,
) -> Result<()> {
    let tools = clients
        .settings
        .mcp_tools(w::Id {
            id: id.clone(),
            ..Default::default()
        })
        .await?
        .into_owned();
    updates.send(Update::McpTools(id, tools.ids)).await?;
    Ok(())
}

async fn speak(clients: &Clients, companion_id: String, text: String) -> Result<()> {
    clients
        .voice
        .speak(w::SpeakRequest {
            companion_id,
            text,
            ..Default::default()
        })
        .await?;
    Ok(())
}

async fn history(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    companion: String,
    before: u64,
) -> Result<()> {
    let history = clients
        .chat
        .get_history(w::HistoryRequest {
            companion_id: companion.clone(),
            limit: 100,
            before,
            ..Default::default()
        })
        .await?
        .into_owned();
    updates
        .send(Update::History(companion, before, history))
        .await?;
    Ok(())
}

async fn send_message(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    query: w::SendRequest,
) -> Result<()> {
    let message_id = query.message_id.clone();
    let error = clients.chat.send(query).await.err().map(|error| {
        error
            .message
            .unwrap_or_else(|| "メッセージを送信できませんでした。".into())
    });
    updates
        .send(Update::SendResult { message_id, error })
        .await?;
    Ok(())
}

/// Probes the model, then stores it on the companion with work and policy
/// selections filled in when they are still missing.
async fn setup_model(
    clients: &Clients,
    mut companion: w::Companion,
    model: w::ModelSelection,
) -> Result<()> {
    let result = clients
        .settings
        .probe(w::ProbeRequest {
            connection_id: model.connection_id.clone(),
            model: Some(model.clone()).into(),
            ..Default::default()
        })
        .await?;
    super::settings::require_probe(&result.into_owned())?;
    companion
        .models
        .retain(|selection| selection.role != model.role);
    for role in [
        w::model_selection::Role::Work,
        w::model_selection::Role::Policy,
    ] {
        if companion.models.iter().all(|item| item.role != role) {
            companion.models.push(w::ModelSelection {
                role: role.into(),
                ..model.clone()
            });
        }
    }
    companion.models.push(model);
    clients
        .state
        .put_companion(w::CompanionChange {
            companion: Some(companion).into(),
            ..Default::default()
        })
        .await?;
    Ok(())
}

/// Reads one character package from disk and imports it.
async fn import(clients: &Clients, path: PathBuf) -> Result<()> {
    use tokio::io::AsyncReadExt as _;
    const LIMIT: u64 = 48 * 1024 * 1024;
    let file = tokio::fs::File::open(path).await?;
    let metadata = file.metadata().await?;
    ensure!(
        metadata.is_file() && metadata.len() <= LIMIT,
        "invalid character file size"
    );
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= LIMIT, "character file too large");
    let package = serde_json::from_slice(&bytes)?;
    clients
        .state
        .import_character(w::ImportRequest {
            package: Some(package).into(),
            ..Default::default()
        })
        .await?;
    Ok(())
}

/// Writes one character package and reports what the host warned about.
async fn export(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    request: w::ExportRequest,
    path: PathBuf,
) -> Result<()> {
    let package = clients.state.export_character(request).await?.into_owned();
    let notice = if package.warnings.is_empty() {
        "書き出しました。".into()
    } else {
        package.warnings.join("\n")
    };
    let created =
        tokio::task::spawn_blocking(move || crate::create_json_atomic(&path, &package)).await??;
    ensure!(created, "export target already exists");
    updates.send(Update::Notice(notice)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::create_json_atomic;

    #[test]
    fn export_publishes_only_complete_new_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("character.json");
        let invalid = std::collections::BTreeMap::from([((1, 2), 3)]);
        assert!(create_json_atomic(&path, &invalid).is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        assert!(create_json_atomic(&path, &"first")?);
        assert!(!create_json_atomic(&path, &"second")?);
        assert_eq!(std::fs::read_to_string(path)?, r#""first""#);
        Ok(())
    }
}
