use super::connection::save_remote_host;
use super::settings::{
    probe, reload, reload_audit, save_credentials, setup_provider, setup_search, setup_voice,
};
use super::*;

pub(super) async fn call(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: Action,
    path: &Path,
) -> Result<()> {
    // Settings writes share the final reload. Other actions return their own result.
    match action {
        Action::PutConnection(query) => clients.settings.put_connection(query).await.map(drop),
        Action::DeleteConnection(query) => {
            clients.settings.delete_connection(query).await.map(drop)
        }
        Action::Credential(query) => clients.settings.set_credential(query).await.map(drop),
        Action::Policy(query) => clients.settings.put_policy(query).await.map(drop),
        Action::PutRule(query) => clients.settings.put_rule(query).await.map(drop),
        Action::DeleteRule(query) => clients.settings.delete_rule(query).await.map(drop),
        Action::PutPlugin(query) => clients.settings.put_plugin(query).await.map(drop),
        Action::DeletePlugin(query) => clients.settings.delete_plugin(query).await.map(drop),
        Action::CredentialBulk(connections, secret) => {
            save_credentials(clients, connections, &secret).await?;
            Ok(())
        }
        Action::Settings => {
            reload(clients, updates).await?;
            let providers = clients.settings.list_providers(w::Empty::default()).await?;
            updates
                .send(Update::Providers(providers.into_owned()))
                .await?;
            return reload_audit(clients, updates).await;
        }
        Action::SetupVoice {
            companion,
            style,
            preset,
        } => {
            setup_voice(clients, &companion, style, preset).await?;
            Ok(())
        }
        Action::SetupSearch { connection, secret } => {
            setup_search(clients, connection, secret).await?;
            Ok(())
        }
        Action::SetupProvider(connection, secret) => {
            return setup_provider(clients, updates, connection, secret).await;
        }
        Action::SetupModel(companion, model) => {
            return setup_model(clients, companion, model).await;
        }
        Action::Probe(query) => return probe(clients, updates, query).await,
        Action::Models(id) => {
            let models = clients
                .settings
                .models(w::Id {
                    id: id.clone(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            updates
                .send(Update::Models {
                    connection: id,
                    ids: models.ids,
                })
                .await?;
            return Ok(());
        }
        Action::McpTools(id) => {
            let tools = clients
                .settings
                .mcp_tools(w::Id {
                    id: id.clone(),
                    ..Default::default()
                })
                .await?
                .into_owned();
            updates.send(Update::McpTools(id, tools.ids)).await?;
            return Ok(());
        }
        Action::History(companion, before) => {
            return history(clients, updates, companion, before).await;
        }
        Action::Send(query) => return send_message(clients, updates, query).await,
        Action::Stop(query) => return Ok(clients.chat.stop(query).await.map(drop)?),
        Action::StopWork(query) => return Ok(clients.work.stop(query).await.map(drop)?),
        Action::Answer(query) => return Ok(clients.settings.answer(query).await.map(drop)?),
        Action::DeviceCapabilities(query) => {
            return Ok(clients.device.set_capabilities(query).await.map(drop)?);
        }
        Action::PutCharacter(query) => {
            return Ok(clients.state.put_character(query).await.map(drop)?);
        }
        Action::DeleteCharacter(query) => {
            return Ok(clients.state.delete_character(query).await.map(drop)?);
        }
        Action::PutCompanion(query) => {
            return Ok(clients.state.put_companion(query).await.map(drop)?);
        }
        Action::DeleteCompanion(query) => {
            return Ok(clients.state.delete_companion(query).await.map(drop)?);
        }
        Action::Preview(id, query) => {
            let preview = clients
                .state
                .preview(query)
                .await
                .map(|reply| reply.into_owned().text);
            updates.send(Update::PreviewReply(id, preview)).await?;
            return Ok(());
        }
        Action::Import(path) => return import(clients, path).await,
        Action::Export(request, path) => return export(clients, updates, request, path).await,
        Action::TestSpeech(companion, text) => return speak(clients, companion, text).await,
        Action::RemoteHost(target) => {
            let saved = save_remote_host(path, target).await?;
            updates.send(Update::RemoteHost(saved)).await?;
            return Ok(());
        }
        Action::Activate(_)
        | Action::AvatarScale(_)
        | Action::ResetHistory
        | Action::Workspace(_)
        | Action::Speaker(_)
        | Action::ClientPlugin { .. } => anyhow::bail!("connection action routed to an RPC worker"),
    }?;
    reload(clients, updates).await
}

async fn speak(clients: &Clients, companion_id: String, text: String) -> Result<()> {
    clients
        .voice
        .speak(w::SpeakRequest {
            mutation: mutation(0),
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
    let key = query.mutation.request_key.clone();
    let error = clients.chat.send(query).await.err().map(|error| {
        error
            .message
            .unwrap_or_else(|| "メッセージを送信できませんでした。".into())
    });
    updates.send(Update::SendResult { key, error }).await?;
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
            mutation: mutation(companion.revision),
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
            mutation: mutation(0),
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
    tokio::task::spawn_blocking(move || save_new(&path, &package)).await??;
    updates.send(Update::Notice(notice)).await?;
    Ok(())
}

fn save_new(path: &Path, package: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let mut writer = std::io::BufWriter::new(file.as_file_mut());
    serde_json::to_writer(&mut writer, package)?;
    writer
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?
        .sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_publishes_only_complete_new_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("character.json");
        let invalid = std::collections::BTreeMap::from([((1, 2), 3)]);
        assert!(save_new(&path, &invalid).is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        save_new(&path, &"first")?;
        assert!(save_new(&path, &"second").is_err());
        assert_eq!(std::fs::read_to_string(path)?, r#""first""#);
        Ok(())
    }
}
