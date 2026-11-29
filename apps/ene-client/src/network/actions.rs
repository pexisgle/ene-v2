use super::settings::{probe, reload, save_connection, setup_provider};
use super::*;

pub(super) async fn call(
    clients: Clients,
    updates: mpsc::Sender<Update>,
    action: Action,
    path: &Path,
) -> Result<()> {
    let settings = match action {
        Action::DeviceCapabilities(change) => {
            clients.device.set_capabilities(change).await?;
            false
        }
        action @ (Action::History(..)
        | Action::Send(..)
        | Action::Stop(..)
        | Action::StopWork(..)
        | Action::Answer(..)) => {
            chat(&clients, &updates, action).await?;
            false
        }
        action @ (Action::Settings
        | Action::SetupProvider(..)
        | Action::SetupModel(..)
        | Action::SetupVoice { .. }
        | Action::SetupSearch { .. }
        | Action::Models(..)
        | Action::McpTools(..)
        | Action::Probe(..)) => setup(&clients, &updates, action).await?,
        action @ (Action::PutConnection(..)
        | Action::DeleteConnection(..)
        | Action::Credential(..)
        | Action::CredentialBulk(..)
        | Action::Policy(..)
        | Action::PutRule(..)
        | Action::DeleteRule(..)
        | Action::PutPlugin(..)
        | Action::DeletePlugin(..)) => {
            write(&clients, action).await?;
            true
        }
        action @ (Action::PutCharacter(..)
        | Action::DeleteCharacter(..)
        | Action::DeleteCompanion(..)
        | Action::PutCompanion(..)
        | Action::Preview(..)
        | Action::Import(..)
        | Action::Export(..)) => {
            state(&clients, &updates, action).await?;
            false
        }
        Action::TestSpeech(companion_id, text) => {
            clients
                .voice
                .speak(w::SpeakRequest {
                    mutation: mutation(0),
                    companion_id,
                    text,
                    ..Default::default()
                })
                .await?;
            false
        }
        Action::RemoteHost(target) => {
            let saved = save_remote_host(path, target).await?;
            updates.send(Update::RemoteHost(saved)).await?;
            false
        }
        Action::Activate(_)
        | Action::AvatarScale(_)
        | Action::ResetHistory
        | Action::Workspace(_)
        | Action::Eyes(_)
        | Action::Input(_)
        | Action::Speaker(_)
        | Action::ClientPlugin { .. } => false,
    };
    if settings {
        reload(&clients, &updates).await?;
    }
    Ok(())
}

/// Chat traffic. The dispatcher routes only the variants matched here.
async fn chat(clients: &Clients, updates: &mpsc::Sender<Update>, action: Action) -> Result<()> {
    match action {
        Action::History(companion, before) => {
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
        }
        Action::Send(query) => {
            let key = query.mutation.request_key.clone();
            let error = clients.chat.send(query).await.err().map(|error| {
                error
                    .message
                    .unwrap_or_else(|| "メッセージを送信できませんでした。".into())
            });
            updates.send(Update::SendResult { key, error }).await?;
        }
        Action::Stop(query) => {
            clients.chat.stop(query).await?;
        }
        Action::StopWork(query) => {
            clients.work.stop(query).await?;
        }
        Action::Answer(query) => {
            clients.settings.answer(query).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Provider and model setup. Returns whether the settings pane must reload.
async fn setup(clients: &Clients, updates: &mpsc::Sender<Update>, action: Action) -> Result<bool> {
    match action {
        Action::Settings => {
            let audit = clients
                .settings
                .audit_history(w::AuditQuery {
                    limit: 50,
                    ..Default::default()
                })
                .await?
                .into_owned();
            updates.send(Update::Audit(audit.items)).await?;
            Ok(true)
        }
        Action::SetupProvider(connection, secret) => {
            setup_provider(clients, updates, connection, secret).await?;
            Ok(false)
        }
        Action::SetupModel(companion, model) => {
            setup_model(clients, companion, model).await?;
            Ok(false)
        }
        Action::SetupVoice { companion, style } => {
            super::settings::setup_voice(clients, &companion, style).await?;
            Ok(true)
        }
        Action::SetupSearch { connection, secret } => {
            let saved = save_connection(clients, connection).await?;
            if let Some(secret) = secret.filter(|value| !value.trim().is_empty()) {
                clients
                    .settings
                    .set_credential(w::CredentialChange {
                        mutation: mutation(saved.revision),
                        connection_id: saved.id.clone(),
                        secret: Some(secret),
                        ..Default::default()
                    })
                    .await?;
            }
            Ok(true)
        }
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
                    connection: Some(id),
                    ids: models.ids,
                })
                .await?;
            Ok(false)
        }
        Action::McpTools(id) => {
            let response = clients
                .settings
                .mcp_tools(w::Id {
                    id,
                    ..Default::default()
                })
                .await?;
            updates
                .send(Update::McpTools(response.into_owned().ids))
                .await?;
            Ok(false)
        }
        Action::Probe(query) => {
            probe(clients, updates, query).await?;
            Ok(false)
        }
        _ => Ok(false),
    }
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

/// Settings writes. Every one of these leaves the settings pane stale.
async fn write(clients: &Clients, action: Action) -> Result<()> {
    match action {
        Action::PutConnection(query) => {
            clients.settings.put_connection(query).await?;
        }
        Action::DeleteConnection(query) => {
            clients.settings.delete_connection(query).await?;
        }
        Action::Credential(query) => {
            clients.settings.set_credential(query).await?;
        }
        Action::CredentialBulk(connections, secret) => {
            for connection in connections {
                clients
                    .settings
                    .set_credential(w::CredentialChange {
                        mutation: mutation(connection.revision),
                        connection_id: connection.id,
                        secret: Some(secret.clone()),
                        ..Default::default()
                    })
                    .await?;
            }
        }
        Action::Policy(query) => {
            clients.settings.put_policy(query).await?;
        }
        Action::PutRule(query) => {
            clients.settings.put_rule(query).await?;
        }
        Action::DeleteRule(query) => {
            clients.settings.delete_rule(query).await?;
        }
        Action::PutPlugin(query) => {
            clients.settings.put_plugin(query).await?;
        }
        Action::DeletePlugin(query) => {
            clients.settings.delete_plugin(query).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Companion and character edits, including package import and export.
async fn state(clients: &Clients, updates: &mpsc::Sender<Update>, action: Action) -> Result<()> {
    match action {
        Action::PutCharacter(query) => {
            clients.state.put_character(query).await?;
        }
        Action::DeleteCharacter(query) => {
            clients.state.delete_character(query).await?;
        }
        Action::DeleteCompanion(query) => {
            clients.state.delete_companion(query).await?;
        }
        Action::PutCompanion(query) => {
            clients.state.put_companion(query).await?;
        }
        Action::Preview(query) => {
            let preview = clients
                .state
                .preview(query)
                .await
                .map(|reply| reply.into_owned().text);
            updates.send(Update::PreviewReply(preview)).await?;
        }
        Action::Import(path) => {
            import(clients, path).await?;
        }
        Action::Export(request, path) => {
            export(clients, updates, request, path).await?;
        }
        _ => {}
    }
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
