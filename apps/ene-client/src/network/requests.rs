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
            live.workers.spawn(async move {
                forward(clients, updates, action, &remote).await;
            });
            Ok(())
        }
    }
}

/// Runs one host round-trip off the connection loop and reports the outcome.
async fn forward(clients: Clients, updates: mpsc::Sender<Update>, action: Action, config: &Path) {
    let setup = matches!(
        action,
        Action::SetupProvider(..) | Action::SetupModel(..) | Action::SetupVoice { .. }
    );
    let saving = Saving::of(&action);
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
    let message = explain(saving, message).to_owned();
    let update = if setup {
        Update::SetupFailed(message)
    } else if conflict {
        Update::SettingsConflict(message)
    } else {
        Update::Notice(message)
    };
    let _closed = updates.send(update).await;
}

/// The settings save a host rejection answers, so its message is explained
/// only where it means that form's missing or invalid input.
#[derive(Clone, Copy)]
enum Saving {
    Connection,
    Character,
    Companion,
    Rule,
    Other,
}

impl Saving {
    fn of(action: &Action) -> Self {
        match action {
            Action::PutConnection(_) | Action::SetupProvider(..) | Action::SetupSearch { .. } => {
                Self::Connection
            }
            Action::PutCharacter(_) => Self::Character,
            Action::PutCompanion(_) => Self::Companion,
            Action::PutRule(_) => Self::Rule,
            _ => Self::Other,
        }
    }
}

/// Explains a host rejection in Japanese, leaving unknown messages as sent.
fn explain(saving: Saving, message: &str) -> &str {
    match (saving, message) {
        (Saving::Connection, "provider name required") => "接続先の名前を入力してください。",
        (
            Saving::Connection,
            "invalid provider endpoint" | "provider endpoint requires HTTPS or local HTTP",
        ) => {
            "URL を確認してください。HTTPS またはローカルの HTTP を指定し、クエリや # 以降は除いてください。"
        }
        (Saving::Connection, "unknown native provider") => {
            "専用 API のアダプターが見つかりません。サービスを選び直すか、詳細設定を確認してください。"
        }
        (
            Saving::Connection,
            "connection endpoint is outside the plugin's declared destinations",
        ) => {
            "このサービスはこの URL に接続できません。URL を確認するか、「OpenAI 互換」を選んでください。"
        }
        (Saving::Connection, "unsupported provider configuration") => {
            "接続方式に必要な項目を入力してください。"
        }
        (Saving::Connection, "provider options must be a JSON object") => {
            "詳細設定には JSON オブジェクトを入力してください。"
        }
        (Saving::Character, "profile must have a name and fit within 16 KiB") => {
            "キャラクターの名前を入力してください。プロフィール全体は 16 KiB 以内に収めてください。"
        }
        (Saving::Companion, "character not found") => "キャラクターを選んでください。",
        (Saving::Companion, "invalid companion avatar override") => {
            "「アバターと配置」の値を確認してください。表示サイズは 50〜200 で指定します。"
        }
        (Saving::Companion, "invalid companion voice override") => {
            "「声と読み上げ」の値を確認してください。話速は 0.5〜2.0、音高は -0.15〜0.15 で指定します。"
        }
        (Saving::Companion, "model role must be assigned once") => "モデル ID を指定してください。",
        (Saving::Companion, "provider not found") => "接続先を選んでください。",
        (Saving::Rule, "valid rule operation pattern required") => {
            "ルールを適用する操作を、空白を含めずに入力してください。"
        }
        (_, "system keychain unavailable") => {
            "OS のキーチェーンを使えないため API キーを保存できません。キーチェーンを有効にするか、環境変数で指定してください。"
        }
        (_, "host operation failed") => "操作に失敗しました。",
        _ => message,
    }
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

#[cfg(test)]
mod tests {
    use super::{Saving, explain};

    #[test]
    fn host_rejections_are_explained_only_for_the_form_they_answer() {
        assert_eq!(
            explain(Saving::Companion, "provider not found"),
            "接続先を選んでください。"
        );
        assert_eq!(
            explain(Saving::Other, "provider not found"),
            "provider not found"
        );
        assert_eq!(
            explain(Saving::Connection, "provider name required"),
            "接続先の名前を入力してください。"
        );
        assert_eq!(
            explain(Saving::Rule, "host operation failed"),
            "操作に失敗しました。"
        );
    }
}
