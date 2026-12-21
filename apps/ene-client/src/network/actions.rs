use super::connection::save_remote_host;
use super::settings::{probe, reload, reload_providers, save, setup_search};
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
        | Action::Policy(_)
        | Action::PutRule(_)
        | Action::DeleteRule(_)
        | Action::PutPlugin(_)
        | Action::InstallPlugin(_)
        | Action::DeletePlugin(_) => call_write(clients, updates, action).await,
        Action::Answer(_)
        | Action::Grant(_)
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
            let key = query.id.clone();
            let result = save(clients, query, secret).await;
            updates
                .send(Update::ConnectionWrite {
                    key,
                    saved_id: result.as_ref().ok().map(|saved| saved.id.clone()),
                })
                .await?;
            result?;
        }
        Action::DeleteConnection(query) => {
            clients.settings.delete_connection(query).await.map(drop)?;
        }
        Action::Policy(query) => clients.settings.put_policy(query).await.map(drop)?,
        Action::PutRule(query) => clients.settings.put_rule(query).await.map(drop)?,
        Action::DeleteRule(query) => clients.settings.delete_rule(query).await.map(drop)?,
        Action::PutPlugin(query) => {
            clients.settings.put_plugin(query).await?;
            reload_providers(clients, updates).await?;
        }
        Action::InstallPlugin(folder) => {
            let archive = tokio::task::spawn_blocking(move || zip_folder(&folder)).await??;
            let change = w::PluginChange {
                archive: Some(archive),
                ..Default::default()
            };
            clients.settings.put_plugin(change).await?;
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

/// Packs a plugin folder, with paths relative to it, for the host to unpack.
fn zip_folder(folder: &Path) -> Result<Vec<u8>> {
    use std::io::Write as _;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut pending = vec![folder.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let kind = std::fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                let name = path
                    .strip_prefix(folder)?
                    .to_string_lossy()
                    .replace('\\', "/");
                let options = zip::write::SimpleFileOptions::default();
                #[cfg(unix)]
                let options = {
                    use std::os::unix::fs::PermissionsExt as _;
                    options.unix_permissions(std::fs::metadata(&path)?.permissions().mode())
                };
                zip.start_file(name, options)?;
                zip.write_all(&std::fs::read(&path)?)?;
            }
        }
    }
    Ok(zip.finish()?.into_inner())
}

async fn call_plain(clients: &Clients, action: Action) -> Result<()> {
    match action {
        Action::Answer(query) => clients.chat.answer(query).await.map(drop)?,
        Action::Grant(query) => clients.device.set_capability(query).await.map(drop)?,
        Action::DeleteCharacter(query) => clients.state.delete_character(query).await.map(drop)?,
        Action::PutCompanion(query) => put_companion(clients, query).await?,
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
        Action::Settings | Action::SetupSearch { .. } | Action::SetupModel(..) => {
            call_setup(clients, updates, action).await
        }
        Action::Probe(query) => probe(clients, updates, query).await,
        Action::Models(id, role) => fetch_models(clients, updates, id, role).await,
        Action::Voices(model) => fetch_voices(clients, updates, model).await,
        Action::McpTools(id) => fetch_mcp_tools(clients, updates, id).await,
        Action::History(companion, before) => history(clients, updates, companion, before).await,
        Action::Send(query) => send_message(clients, updates, query).await,
        Action::Import(path) => import(clients, path).await,
        Action::Export(request, path) => export(clients, updates, request, path).await,
        Action::Speak(companion, text) => speak(clients, companion, text).await,
        Action::RemoteHost(target) => {
            let saved = save_remote_host(path, target).await?;
            updates.send(Update::RemoteHost(saved)).await?;
            Ok(())
        }
        Action::Install(request) => super::install::run(clients, updates, request).await,
        Action::CancelInstall(target) => {
            clients.providers.cancel_install(target).await?;
            Ok(())
        }
        Action::Uninstall(target, role) => {
            let id = target.connection_id.clone();
            clients.providers.uninstall(target).await?;
            fetch_models(clients, updates, id, role).await
        }
        Action::ResourceLevel(level) => {
            let settings = clients
                .settings
                .put_resource_level(w::ResourceLevel {
                    level,
                    ..Default::default()
                })
                .await?;
            updates
                .send(Update::Settings(settings.into_owned()))
                .await?;
            Ok(())
        }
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
        Action::SetupSearch { connection, secret } => {
            setup_search(clients, connection, secret).await?;
            reload(clients, updates).await
        }
        Action::SetupModel(companion, model) => setup_model(clients, companion, model).await,
        _ => Ok(()),
    }
}

pub(super) async fn fetch_models(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    id: String,
    role: w::model_selection::Role,
) -> Result<()> {
    let models = clients
        .providers
        .list_models(w::ModelListRequest {
            role: role.into(),
            id: id.clone(),
            ..Default::default()
        })
        .await?
        .into_owned();
    updates
        .send(Update::Models {
            connection: id,
            role,
            list: models,
        })
        .await?;
    Ok(())
}

async fn fetch_voices(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    model: w::ModelSelection,
) -> Result<()> {
    let voices = clients
        .providers
        .get_model(w::ModelListRequest {
            id: model.connection_id,
            role: model.role,
            model: model.model,
            ..Default::default()
        })
        .await?
        .into_owned();
    updates
        .send(Update::Voices(
            voices.voices.into_option().unwrap_or_default(),
        ))
        .await?;
    Ok(())
}

async fn fetch_mcp_tools(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    id: String,
) -> Result<()> {
    let tested = clients
        .settings
        .probe(w::ProbeRequest {
            connection_id: id.clone(),
            ..Default::default()
        })
        .await?
        .into_owned();
    let names = tested.tools.into_iter().map(|tool| tool.name).collect();
    updates.send(Update::McpTools(id, names)).await?;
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
    clients.state.put_companion(companion).await?;
    Ok(())
}

/// Reads one character package from disk and imports it.
/// Saves a companion. A VRM file picked in the editor is first imported as an
/// avatar-only material, and the companion takes that avatar's ID.
async fn put_companion(clients: &Clients, mut companion: w::Companion) -> Result<()> {
    const LIMIT: usize = 32 * 1024 * 1024;
    let avatar = companion.avatar.trim();
    let is_id = avatar.len() == 64 && avatar.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !avatar.is_empty() && !is_id {
        let path = PathBuf::from(avatar);
        let name = path.file_stem().map_or_else(
            || "VRM".to_owned(),
            |stem| stem.to_string_lossy().into_owned(),
        );
        let bytes = tokio::fs::read(&path).await?;
        ensure!(bytes.len() <= LIMIT, "avatar file too large");
        let material = clients
            .state
            .import_character(w::CharacterPackage {
                version: 1,
                name,
                avatar: bytes,
                ..Default::default()
            })
            .await?
            .into_owned();
        companion.avatar = material.avatar;
    }
    clients.state.put_companion(companion).await?;
    Ok(())
}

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
    let package: w::CharacterPackage = serde_json::from_slice(&bytes)?;
    clients.state.import_character(package).await?;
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
