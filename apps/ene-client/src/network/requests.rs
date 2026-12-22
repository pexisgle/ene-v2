//! What the desktop asks the host to do while a connection is live.
//!
//! Everything the connection loop must not wait on is handed to `forward`, which
//! runs the round-trip in a worker task and reports the outcome as an update.

use super::session::upsert_activation;
use super::*;

/// How often the settings row hears how far a plugin's download got.
const PROGRESS_TICK: Duration = Duration::from_millis(200);

/// Applies one request from the desktop.
pub(super) async fn request(
    network: &mut Network,
    action: Action,
    live: &mut Session<'_>,
) -> Result<()> {
    match action {
        Action::AvatarScale(companion, percent) => resize(companion, percent, live).await,
        Action::EraseHistory => {
            live.clients
                .settings
                .erase_history(w::Empty::default())
                .await?;
            Ok(())
        }
        Action::Activate(companion) => {
            let request = w::ActivationRequest {
                device_id: live.device.clone(),
                companion_id: companion,
                ..Default::default()
            };
            let entry = live.clients.device.activate(request).await?.into_owned();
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
    let setup = matches!(action, Action::SetupModel(..));
    let Err(error) = Box::pin(call(&clients, &updates, action, config)).await else {
        if setup {
            let _closed = updates.send(Update::SetupFinished).await;
        }
        return;
    };
    let reason = error
        .downcast_ref::<connectrpc::ConnectError>()
        .map_or(w::ErrorReason::Unspecified, w::error_reason);
    let message = explain(reason).to_owned();
    let update = if setup {
        Update::SetupFailed(message)
    } else {
        Update::Notice(message)
    };
    let _closed = updates.send(update).await;
}

/// Explains a refused call in Japanese. The host's own English never reaches
/// the screen, so a reason this build does not know reads as a plain failure.
pub(crate) fn explain(reason: w::ErrorReason) -> &'static str {
    use w::ErrorReason as R;
    match reason {
        R::ChangedElsewhere => "ほかの端末で変更されました。開き直してから保存してください。",
        R::CompanionTalking => "会話中のため削除できません。返事が終わってから削除してください。",
        R::CompanionWorking => {
            "作業中のため削除できません。作業が終わるのを待つか、チャットで作業を止めるよう伝えてから削除してください。"
        }
        R::NameRequired => "名前を入力してください。",
        R::InvalidEndpoint => {
            "URL を確認してください。HTTPS またはローカルの HTTP を指定し、クエリや # 以降は除いてください。"
        }
        R::IncompleteConnection => "接続方式に必要な項目を入力してください。",
        R::OptionsNotObject => "詳細設定には JSON オブジェクトを入力してください。",
        R::ProfileTooLarge => "性格の設定は 16 KiB 以内に収めてください。",
        R::InvalidCompanion => "姿と声の値を確認してください。",
        R::ModelRequired => "モデルを選んでください。",
        R::ProviderNotFound => "接続先が見つかりません。選び直してください。",
        R::InvalidRule => "ルールを適用する操作を、空白を含めずに入力してください。",
        R::KeychainUnavailable => {
            "OS のキーチェーンを使えないため API キーを保存できません。キーチェーンを有効にするか、環境変数で指定してください。"
        }
        R::InvalidPlugin => {
            "フォルダーに正しい plugin.json がないか、展開できないファイルが含まれています。"
        }
        R::PluginTooLarge => "プラグインが大きすぎます（32 MiB まで）。",
        R::ProviderRejectedCredentials => {
            "接続先に API キーを断られました。キーを確認してください。"
        }
        R::ProviderDenied => "接続先で使う権限がありません。",
        R::ProviderRateLimited => "接続先の利用上限に達しました。しばらくしてから試してください。",
        R::ProviderRejectedRequest => "接続先に断られました。モデルと詳細設定を確認してください。",
        R::ProviderHasNoModel => "接続先にそのモデルがありません。",
        R::ProviderUnavailable => "接続先につながりません。",
        R::Cancelled => "キャンセルしました。",
        R::ChecksumMismatch => {
            "ダウンロードしたファイルが公開されているチェックサムと一致しません。もう一度お試しください。"
        }
        R::DiskFull => "ディスクの空き容量が足りません。",
        R::MemoryInsufficient => "この環境のメモリでは選んだモデルを動かせません。",
        R::DownloadUnreachable => {
            "ダウンロード先に接続できません。ネットワークを確認して、もう一度お試しください。"
        }
        R::ServerStartFailed => {
            "ローカルサーバーを起動できませんでした。メモリが足りない可能性があります。"
        }
        R::Busy => "ほかのダウンロードが終わるまでお待ちください。",
        R::NoPrebuiltServer => {
            "この環境向けのビルド済みサーバーがありません。ENE_HOST_LLAMA_SERVER などの環境変数でサーバーを指定してください。"
        }
        R::InstallFailed => "モデルの準備に失敗しました。ホストのログを確認してください。",
        R::Unspecified => "操作に失敗しました。",
    }
}

async fn resize(companion: Option<String>, percent: f32, live: &Session<'_>) -> Result<()> {
    if let Some(avatars) = &live.state.avatars {
        avatars.resize(companion.clone(), percent);
    }
    live.state
        .updates
        .send(Update::AvatarScale(companion, percent))
        .await?;
    Ok(())
}

/// Adds or removes a client plugin, then re-registers its capabilities.
async fn set_plugin(
    network: &mut Network,
    change: crate::plugins::Change,
    live: &Session<'_>,
) -> Result<()> {
    let mut catalog = network.plugin_catalog.clone();
    // Fetching a plugin's programs can take a minute, so its row keeps up with
    // the download, and can ask to stop it, while this waits for the start.
    let progress = catalog.progress();
    let updates = live.state.updates.clone();
    let mut ticks = tokio::time::interval(PROGRESS_TICK);
    let selected = {
        let change = catalog.change(change);
        tokio::pin!(change);
        loop {
            tokio::select! {
                selected = &mut change => break selected,
                _ = ticks.tick() => {
                    if progress.step().is_some() {
                        let _closed = updates.send(Update::ClientPluginDownload).await;
                    }
                }
            }
        }
    };
    let Ok(selected) = selected else {
        live.state
            .updates
            .send(Update::Notice(
                "端末プラグインの追加・削除を適用できません。".into(),
            ))
            .await?;
        return Ok(());
    };
    network.plugin_catalog = catalog;
    network.plugins = selected.plugins.into();
    let declared = network.refresh_capabilities(live.watch_available);
    if declared.changed {
        live.publish_device(&network.device);
    }
    // The host takes a declaration as a whole, so a plugin whose tools did not
    // fit is said out loud instead of quietly missing.
    if declared.left_out {
        live.state
            .updates
            .send(Update::Notice(
                "端末の能力が多すぎるため、一部のプラグインのツールを申告できませんでした。".into(),
            ))
            .await?;
    }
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
    // The folder's tools are part of what this device declares, so the whole
    // declaration is built again from its sources and the host hears it.
    let opened = workspace.path().to_owned();
    network.workspace = Some(std::sync::Arc::new(workspace));
    if network.refresh_capabilities(live.watch_available).changed {
        live.publish_device(&network.device);
    }
    live.state.updates.send(Update::Workspace(opened)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{explain, w};

    #[test]
    fn a_refusal_is_explained_by_its_reason_and_never_in_the_hosts_words() {
        let refused = |reason: w::ErrorReason| {
            let detail = w::ErrorDetail {
                reason: reason.into(),
                ..Default::default()
            };
            connectrpc::ConnectError::invalid_argument("name required").with_detail(
                connectrpc::ErrorDetail::from_message(w::ERROR_DETAIL, &detail),
            )
        };
        let shown = |error: &connectrpc::ConnectError| explain(w::error_reason(error));
        assert_eq!(
            shown(&refused(w::ErrorReason::NameRequired)),
            "名前を入力してください。"
        );
        // An install failure reads in its own words too, and one with no fixed
        // reason stays generic instead of leaking the host's message.
        assert_eq!(
            shown(&refused(w::ErrorReason::DiskFull)),
            "ディスクの空き容量が足りません。"
        );
        assert_eq!(
            shown(&refused(w::ErrorReason::NoPrebuiltServer)),
            "この環境向けのビルド済みサーバーがありません。ENE_HOST_LLAMA_SERVER などの環境変数でサーバーを指定してください。"
        );
        assert_eq!(
            shown(&refused(w::ErrorReason::Unspecified)),
            "操作に失敗しました。"
        );
        assert_eq!(
            shown(&connectrpc::ConnectError::invalid_argument("name required")),
            "操作に失敗しました。"
        );
    }

    #[test]
    fn a_failed_connection_check_says_why() {
        let probed = |status: w::probe_result::Status| {
            let reply = w::ProbeResult {
                status: status.into(),
                ..Default::default()
            };
            super::super::settings::require_probe(&reply)
                .err()
                .map(|error| explain(w::error_reason(&error)))
        };
        assert_eq!(probed(w::probe_result::Status::Ok), None);
        assert_eq!(
            probed(w::probe_result::Status::Authentication),
            Some("接続先に API キーを断られました。キーを確認してください。")
        );
        assert_eq!(
            probed(w::probe_result::Status::Unreachable),
            Some("接続先につながりません。")
        );
    }
}
