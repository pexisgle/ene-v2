//! What the desktop asks the host to do while a connection is live.
//!
//! Everything the connection loop must not wait on is handed to `forward`, which
//! runs the round-trip in a worker task and reports the outcome as an update.

use super::session::{activate, upsert_activation};
use super::*;

/// Applies one request from the desktop.
pub(super) async fn request(
    network: &mut Network,
    action: Action,
    live: &mut Session<'_>,
) -> Result<()> {
    match action {
        Action::AvatarScale(scale) => resize(scale, live).await,
        Action::ResetHistory => reset_history(network, live).await,
        Action::Activate(companion) => {
            let entry = activate(&live.clients, &live.device, &companion, false).await?;
            live.state
                .activation
                .send_if_modified(|active| upsert_activation(active, entry));
            Ok(())
        }
        Action::ClientPlugin(change) => set_plugin(network, change, live).await,
        Action::Workspace(path) => open_workspace(network, path, live).await,
        Action::Speaker(yes) => {
            network.speaker = yes;
            live.speaking.send_replace(yes);
            Ok(())
        }
        action => {
            let clients = live.clients.clone();
            let updates = live.state.updates.clone();
            let remote = network.remote_config.clone();
            let setup = matches!(
                action,
                Action::SetupProvider(..) | Action::SetupModel(..) | Action::SetupVoice { .. }
            );
            live.workers.spawn(async move {
                forward(clients, updates, action, &remote, setup).await;
            });
            Ok(())
        }
    }
}

/// Runs one host round-trip off the connection loop and reports the outcome.
async fn forward(
    clients: Clients,
    updates: mpsc::Sender<Update>,
    action: Action,
    config: &Path,
    setup: bool,
) {
    let saving_connection = matches!(
        &action,
        Action::PutConnection(_) | Action::SetupProvider(..) | Action::SetupSearch { .. }
    );
    let Err(error) = Box::pin(call(&clients, &updates, action, config)).await else {
        if setup {
            let _closed = updates.send(Update::SetupFinished).await;
        }
        return;
    };
    let conflict = error
        .downcast_ref::<connectrpc::ConnectError>()
        .is_some_and(|error| error.code == connectrpc::ErrorCode::Aborted);
    let message = error
        .downcast_ref::<connectrpc::ConnectError>()
        .and_then(|error| error.message.as_deref())
        .unwrap_or("操作に失敗しました。");
    let message = if saving_connection {
        match message {
            "invalid provider endpoint" | "provider endpoint requires HTTPS or local HTTP" => {
                "URL を確認してください。HTTPS またはローカルの HTTP を指定し、クエリや # 以降は除いてください。"
            }
            "unknown native provider" => {
                "専用 API のアダプターが見つかりません。サービスを選び直すか、詳細設定を確認してください。"
            }
            "connection endpoint is outside the plugin's declared destinations" => {
                "このサービスはこの URL に接続できません。URL を確認するか、「OpenAI 互換」を選んでください。"
            }
            "unsupported provider configuration" => "接続方式に必要な項目を入力してください。",
            "provider options must be a JSON object" => {
                "詳細設定には JSON オブジェクトを入力してください。"
            }
            _ => message,
        }
    } else {
        message
    };
    let message = match message {
        "system keychain unavailable" =>
            "OS のキーチェーンを使えないため API キーを保存できません。キーチェーンを有効にするか、環境変数で指定してください。",
        "host operation failed" => "操作に失敗しました。",
        _ => message,
    }
    .to_owned();
    let update = if setup {
        Update::SetupFailed(message)
    } else if conflict {
        Update::SettingsConflict(message)
    } else {
        Update::Notice(message)
    };
    let _closed = updates.send(update).await;
}

async fn resize(scale: f32, live: &Session<'_>) -> Result<()> {
    if let Some(avatars) = &live.state.avatars {
        avatars.resize(scale);
        live.state.updates.send(Update::AvatarScale(scale)).await?;
    }
    Ok(())
}

/// Clears the host history, which only the local host keeps.
async fn reset_history(network: &Network, live: &Session<'_>) -> Result<()> {
    if network.local_host.is_some() && live.local {
        live.clients
            .settings
            .reset_history(w::Empty::default())
            .await?;
    }
    Ok(())
}

/// Adds or removes a client plugin, then re-registers its capabilities.
async fn set_plugin(
    network: &mut Network,
    change: crate::plugins::Change,
    live: &Session<'_>,
) -> Result<()> {
    let mut catalog = network.plugin_catalog.clone();
    let Ok(selected) = catalog.change(change, &network.stop).await else {
        live.state
            .updates
            .send(Update::Notice(
                "端末プラグインの追加・削除を適用できません。".into(),
            ))
            .await?;
        return Ok(());
    };
    let mut device = network.device.clone();
    device
        .capabilities
        .retain(|cap| !cap.name.starts_with("body.plugin."));
    if network.renderer.as_ref().is_some_and(Renderer::available) {
        device.capabilities.extend(
            selected
                .plugins
                .iter()
                .filter_map(crate::plugins::ClientPlugin::capability),
        );
    }
    live.clients.register_device(device.clone()).await?;
    network.device = device;
    network.plugin_catalog = catalog;
    network.plugins = selected.plugins.into();
    live.plugins_changed.send_replace(network.plugins.clone());
    live.state
        .updates
        .send(Update::ClientPlugins(
            network.plugin_catalog.preferences.clone(),
            selected.rows,
        ))
        .await?;
    Ok(())
}

/// Opens a workspace, publishes its capabilities and keeps it for file tools.
async fn open_workspace(network: &mut Network, path: PathBuf, live: &Session<'_>) -> Result<()> {
    let Ok(workspace) = crate::workspace::Workspace::open(&path) else {
        live.state
            .updates
            .send(Update::Notice("作業フォルダーを開けません。".into()))
            .await?;
        return Ok(());
    };
    let mut device = network.device.clone();
    device
        .capabilities
        .retain(|cap| !cap.name.starts_with(crate::workspace::PREFIX));
    device.capabilities.extend(workspace.specs());
    live.clients.register_device(device.clone()).await?;
    network.device = device;
    live.state
        .updates
        .send(Update::Workspace(workspace.path().to_owned()))
        .await?;
    network.workspace = Some(std::sync::Arc::new(workspace));
    Ok(())
}
