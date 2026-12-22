//! A download the host runs: one request, then the role's models are listed
//! again each second until no download is running.

use super::settings::reload;
use super::*;
use std::time::Duration;

/// How often a running download is polled.
const POLL: Duration = Duration::from_secs(1);

pub(super) async fn run(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    request: w::InstallRequest,
) -> Result<()> {
    let target = request.target.as_option().cloned().unwrap_or_default();
    let role = request.role.as_known().unwrap_or_default();
    clients.providers.install(request).await?;
    if target.model_id.is_empty() {
        updates
            .send(Update::Notice("エンジンの更新を始めました。".into()))
            .await?;
        return Ok(());
    }
    loop {
        tokio::time::sleep(POLL).await;
        let list = clients
            .providers
            .list_models(w::ModelListRequest {
                id: target.connection_id.clone(),
                role: role.into(),
                ..Default::default()
            })
            .await?
            .into_owned();
        let install = list
            .models
            .iter()
            .find(|model| model.id == target.model_id)
            .and_then(|model| model.install.as_option().cloned())
            .unwrap_or_default();
        updates
            .send(Update::Models {
                connection: target.connection_id.clone(),
                role,
                list,
            })
            .await?;
        if install.status != w::install_state::Status::Running {
            // A finished download assigned the model to its companion.
            reload(clients, updates).await?;
            let notice = match install
                .reason
                .as_known()
                .filter(|reason| *reason != w::ErrorReason::Unspecified)
            {
                // A finished download assigned the model to its companion.
                None => "モデルの準備ができました。".to_owned(),
                Some(reason) => format!(
                    "モデルの準備に失敗しました: {}",
                    crate::network::explain(reason)
                ),
            };
            updates.send(Update::Notice(notice)).await?;
            return Ok(());
        }
    }
}
