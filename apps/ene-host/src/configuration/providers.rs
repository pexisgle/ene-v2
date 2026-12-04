//! Credential retention for connections.
use crate::{model::receiver, store};
use anyhow::Result;
use ene_rpc::Connection;
use sqlx::SqliteConnection;

/// Keeps the stored credential when the receiver is unchanged or only the URL
/// moved, so editing an endpoint doesn't make the user enter the key again; any
/// other receiver change drops it. Returns whether the stored credential must
/// be rebound to the new receiver.
pub(super) async fn retain_credential(
    db: &mut SqliteConnection,
    value: &mut Connection,
) -> Result<bool> {
    let Some(old) = store::get::<Connection>(db, "connection", &value.id).await? else {
        value.credential_configured = false;
        return Ok(false);
    };
    let after = receiver(value).ok();
    let unchanged = after.is_some() && receiver(&old).ok() == after;
    let moved = !unchanged && after.is_some() && {
        let mut relocated = old.clone();
        relocated.endpoint.clone_from(&value.endpoint);
        receiver(&relocated).ok() == after
    };
    let keep = unchanged || moved;
    value.credential_configured = old.credential_configured && keep;
    if !keep && old.credential_env == value.credential_env {
        value.credential_env = None;
    }
    Ok(moved && value.credential_configured)
}

#[cfg(test)]
#[tokio::test]
async fn editing_only_the_url_keeps_the_credential() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let change = |connection: Connection, revision: i64| ene_rpc::ConnectionChange {
                mutation: Some(ene_rpc::Mutation {
                    request_key: uuid::Uuid::new_v4().to_string(),
                    revision,
                    ..Default::default()
                })
                .into(),
                connection: Some(connection).into(),
                ..Default::default()
            };
            let destination = "SELECT destination FROM credentials WHERE connection_id='mcp'";
            let saved = actor
                .put_connection(change(
                    Connection {
                        id: "mcp".into(),
                        name: "mcp".into(),
                        kind: ene_rpc::ProviderKind::McpHttp.into(),
                        endpoint: "https://one.example/mcp".into(),
                        ..Default::default()
                    },
                    0,
                ))
                .await?;
            let mut tx = actor.db.begin().await?;
            let mut configured = saved;
            configured.credential_configured = true;
            store::put_setting(&mut tx, configured.revision, &mut configured).await?;
            sqlx::query("INSERT INTO credentials VALUES('mcp',?,'slot')")
                .bind(receiver(&configured)?)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;

            let revision = configured.revision;
            configured.endpoint = "https://two.example/mcp".into();
            let moved = actor.put_connection(change(configured, revision)).await?;
            assert!(moved.credential_configured);
            assert_eq!(
                sqlx::query_scalar::<_, String>(destination)
                    .fetch_one(&actor.db)
                    .await?,
                receiver(&moved)?
            );

            // Changing how the key is sent is more than a URL edit.
            let revision = moved.revision;
            let mut header = moved;
            header.auth_header = "X-Api-Key".into();
            let header = actor.put_connection(change(header, revision)).await?;
            assert!(!header.credential_configured);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
