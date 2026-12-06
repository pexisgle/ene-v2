//! The host's local inference runtime: one request, then the job it started
//! is followed until it ends.

use super::settings::reload;
use super::*;
use std::time::Duration;

/// How often a running setup or update is polled.
const POLL: Duration = Duration::from_secs(1);

pub(super) async fn run(
    clients: &Clients,
    updates: &mpsc::Sender<Update>,
    action: LocalAction,
) -> Result<()> {
    let follows = match action {
        LocalAction::Refresh => false,
        LocalAction::Setup(request) => {
            clients.local.setup(request).await?;
            true
        }
        LocalAction::Update => {
            clients.local.update(w::Empty::default()).await?;
            true
        }
        LocalAction::CheckUpdates => {
            let status = clients.local.check_updates(w::Empty::default()).await?;
            updates
                .send(Update::LocalRuntime(Box::new(status.into_owned())))
                .await?;
            return Ok(());
        }
        LocalAction::Remove(id) => {
            let status = clients
                .local
                .remove_model(w::Id {
                    id,
                    ..Default::default()
                })
                .await?;
            updates
                .send(Update::LocalRuntime(Box::new(status.into_owned())))
                .await?;
            return Ok(());
        }
        LocalAction::SetLevel(level) => {
            let status = clients
                .local
                .set_resource_level(w::LocalResourceLevel {
                    level,
                    ..Default::default()
                })
                .await?;
            updates
                .send(Update::LocalRuntime(Box::new(status.into_owned())))
                .await?;
            return Ok(());
        }
        LocalAction::Cancel => {
            clients.local.cancel(w::Empty::default()).await?;
            false
        }
    };
    loop {
        let status = clients.local.get(w::Empty::default()).await?.into_owned();
        let job = status.job.as_option().cloned().unwrap_or_default();
        updates.send(Update::LocalRuntime(Box::new(status))).await?;
        if !job.running {
            if follows {
                // A finished setup created the managed connection.
                reload(clients, updates).await?;
                updates
                    .send(Update::Notice(if job.error.is_empty() {
                        "ローカルモデルの準備ができました。".into()
                    } else {
                        "ローカルモデルの準備に失敗しました。".into()
                    }))
                    .await?;
            }
            return Ok(());
        }
        tokio::time::sleep(POLL).await;
    }
}
