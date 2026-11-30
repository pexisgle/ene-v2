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
    live: &mut Live<'_>,
) -> Result<()> {
    match action {
        Action::AvatarScale(scale) => resize(network, scale, live).await,
        Action::ResetHistory => reset_history(network, live).await,
        Action::Activate(companion) => {
            let entry = activate(&live.clients, &live.device, &companion, false).await?;
            live.activation
                .send_if_modified(|active| upsert_activation(active, entry));
            Ok(())
        }
        Action::Eyes(eyes) => set_eyes(network, eyes, live).await,
        Action::ClientPlugin { path, enabled } => set_plugin(network, path, enabled, live).await,
        Action::Workspace(path) => open_workspace(network, path, live).await,
        Action::Input(enabled) => set_input(network, enabled, live).await,
        Action::Speaker(yes) => {
            *live.speaker = yes;
            live.speaking.send_replace(yes);
            Ok(())
        }
        action => {
            let clients = live.clients.clone();
            let updates = live.updates.clone();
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
    let Err(error) = Box::pin(call(clients, updates.clone(), action, config)).await else {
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
        .unwrap_or("操作に失敗しました。")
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

/// Resizes every installed character and records the new scale.
async fn resize(network: &mut Network, scale: f32, live: &Live<'_>) -> Result<()> {
    let Some(renderer) = &network.renderer else {
        return Ok(());
    };
    for character in live.installed.using_default_scale() {
        let result = renderer
            .command(Body::Resize {
                character: character.clone(),
                size_percent: scale,
            })
            .await;
        if !matches!(result, Ok(true)) {
            let _closed = live
                .updates
                .send(Update::Notice(
                    "アバターのサイズを変更できませんでした。".into(),
                ))
                .await;
        }
    }
    network.avatar_scale = scale;
    live.updates.send(Update::AvatarScale(scale)).await?;
    Ok(())
}

/// Clears the host history, which only the local host keeps.
async fn reset_history(network: &Network, live: &Live<'_>) -> Result<()> {
    if network.local_host.is_some() && live.local {
        live.clients
            .settings
            .reset_history(w::Empty::default())
            .await?;
    }
    Ok(())
}

/// Turns the `eye.watch` capability on or off and re-registers the device.
async fn set_eyes(network: &mut Network, eyes: bool, live: &Live<'_>) -> Result<()> {
    network.device.eyes_enabled = eyes;
    network
        .device
        .capabilities
        .retain(|cap| cap.name != "eye.watch");
    if eyes && observation::supported() {
        network
            .device
            .capabilities
            .push(observation::watch_capability());
    }
    if !eyes {
        network.watch.lock().take();
    }
    let changed = live
        .clients
        .device
        .register_device(w::DeviceChange {
            mutation: mutation(0),
            device: Some(network.device.clone()).into(),
            ..Default::default()
        })
        .await;
    match changed {
        Ok(reply) => {
            let device = reply.into_owned();
            live.eye_enabled.send_replace(
                device.eyes_enabled
                    && device
                        .capabilities
                        .iter()
                        .any(|capability| capability.name == "eye.watch"),
            );
        }
        Err(error) => {
            live.eye_enabled.send_replace(false);
            let message = error
                .message
                .unwrap_or_else(|| "操作に失敗しました。".into());
            live.updates.send(Update::Notice(message)).await?;
        }
    }
    Ok(())
}

/// Adds or removes a client plugin, then re-registers its capabilities.
async fn set_plugin(
    network: &mut Network,
    path: PathBuf,
    enabled: bool,
    live: &Live<'_>,
) -> Result<()> {
    let mut paths = network.plugin_paths.clone();
    paths.retain(|item| *item != path);
    if enabled {
        paths.push(path);
    }
    let candidate = paths.clone();
    let loaded =
        tokio::task::spawn_blocking(move || crate::plugins::ClientPlugin::load(&candidate)).await?;
    let Ok(loaded) = loaded else {
        live.updates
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
            loaded
                .iter()
                .filter_map(crate::plugins::ClientPlugin::capability),
        );
    }
    live.clients
        .device
        .register_device(w::DeviceChange {
            mutation: mutation(0),
            device: Some(device.clone()).into(),
            ..Default::default()
        })
        .await?;
    network.device = device;
    network.plugin_paths = paths;
    network.plugins = loaded.into();
    live.plugins_changed.send_replace(network.plugins.clone());
    live.updates
        .send(Update::ClientPlugins(network.plugin_paths.clone()))
        .await?;
    Ok(())
}

/// Opens a workspace, publishes its capabilities and keeps it for file tools.
async fn open_workspace(network: &mut Network, path: PathBuf, live: &Live<'_>) -> Result<()> {
    let Ok(workspace) = crate::workspace::Workspace::open(&path) else {
        live.updates
            .send(Update::Notice("作業フォルダーを開けません。".into()))
            .await?;
        return Ok(());
    };
    let mut device = network.device.clone();
    device
        .capabilities
        .retain(|cap| !cap.name.starts_with(crate::workspace::PREFIX));
    device.capabilities.extend(workspace.specs());
    live.clients
        .device
        .register_device(w::DeviceChange {
            mutation: mutation(0),
            device: Some(device.clone()).into(),
            ..Default::default()
        })
        .await?;
    network.device = device;
    live.updates
        .send(Update::Workspace(workspace.path().to_owned()))
        .await?;
    network.workspace = Some(std::sync::Arc::new(workspace));
    Ok(())
}

/// Enables or disables the `desktop.input` capability.
async fn set_input(network: &mut Network, enabled: bool, live: &mut Live<'_>) -> Result<()> {
    live.frames.clear();
    live.capture_scope.cancel();
    let scope = live.scope.clone();
    live.capture_scope = scope.child_token();
    network
        .device
        .capabilities
        .retain(|cap| cap.name != "desktop.input");
    if enabled && crate::computer::available() {
        network
            .device
            .capabilities
            .push(crate::computer::capability());
    }
    live.clients
        .device
        .register_device(w::DeviceChange {
            mutation: mutation(0),
            device: Some(network.device.clone()).into(),
            ..Default::default()
        })
        .await?;
    Ok(())
}
