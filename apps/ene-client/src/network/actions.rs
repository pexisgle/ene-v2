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
            reload_audit(clients, updates).await?;
            Ok(())
        }
        Action::SetupVoice { companion, style } => {
            setup_voice(clients, &companion, style).await?;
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
                    id,
                    ..Default::default()
                })
                .await?
                .into_owned();
            updates.send(Update::McpTools(tools.ids)).await?;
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
        Action::Preview(query) => {
            let preview = clients
                .state
                .preview(query)
                .await
                .map(|reply| reply.into_owned().text);
            updates.send(Update::PreviewReply(preview)).await?;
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
        | Action::Eyes(_)
        | Action::Input(_)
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
    ensure!(
        tokio::fs::metadata(&path).await?.len() <= 48 * 1024 * 1024,
        "character file too large"
    );
    let package = serde_json::from_slice(&tokio::fs::read(path).await?)?;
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
    save_new(path, &package).await?;
    updates
        .send(Update::Notice(if package.warnings.is_empty() {
            "書き出しました。".into()
        } else {
            package.warnings.join("\n")
        }))
        .await?;
    Ok(())
}

async fn save_new(path: PathBuf, package: &impl Serialize) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let bytes = serde_json::to_vec(package)?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(&bytes).await?;
    file.sync_all().await?;
    Ok(())
}

/// Writes or removes the protected remote host target in the desktop configuration directory.
///
/// The token never leaves the private config file, and the endpoint is validated
/// with the same https-only rules the client enforces at connect time.
pub(super) async fn save_remote_host(
    path: &Path,
    target: Option<RemoteHost>,
) -> Result<Option<String>> {
    let runtime = path
        .parent()
        .context("remote configuration has no parent directory")?
        .to_owned();
    tokio::task::spawn_blocking(move || {
        use private_fs::{Durability, PrivateDir};
        let file = runtime.join("remote.json");
        let Some(target) = target else {
            if file.exists() {
                PrivateDir::ensure(&runtime)?.remove_file("remote.json", Durability::None)?;
            }
            return Ok(None);
        };
        let endpoint = target.endpoint.trim().to_owned();
        ene_rpc::validate_remote_endpoint(&endpoint)
            .map_err(|error| anyhow::anyhow!("remote endpoint rejected: {error}"))?;
        anyhow::ensure!(
            !target.token.trim().is_empty(),
            "remote host token required"
        );
        if let Some(parent) = runtime.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::json!({ "endpoint": endpoint, "token": target.token.trim() });
        PrivateDir::ensure(&runtime)?
            .write_atomic_durable("remote.json", &serde_json::to_vec(&payload)?)?;
        Ok(Some(endpoint))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remote_credentials_are_written_to_the_same_private_path_used_on_launch() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = super::super::remote_path(&root.path().join("desktop-v2.json"));
        let target = RemoteHost {
            endpoint: "https://ene.example.com/rpc".into(),
            token: "fixture-token".into(),
        };
        assert_eq!(
            save_remote_host(&path, Some(target)).await?.as_deref(),
            Some("https://ene.example.com/rpc")
        );
        let file = std::fs::File::open(&path)?;
        private_fs::verify(&file)?;
        let value: Value = serde_json::from_reader(file)?;
        assert_eq!(value["token"], "fixture-token");
        save_remote_host(&path, None).await?;
        assert!(!path.exists());
        Ok(())
    }
}
