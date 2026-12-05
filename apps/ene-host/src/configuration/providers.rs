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

/// Every server that speaks OpenAI's protocol was an `openai` connection
/// before `openai-compatible` told OpenAI's own API apart from the others.
/// Moves the model connections that do not reach OpenAI's API to the adapter
/// that says what they are, and rebinds their stored credential to the
/// changed receiver so the key keeps working. Running it again changes
/// nothing.
pub(crate) async fn split_openai_compatible(db: &sqlx::SqlitePool) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    for mut connection in store::list::<Connection>(&mut tx, "connection").await? {
        if connection.kind != ene_rpc::ProviderKind::Model
            || connection.adapter != "openai"
            || crate::model::openai_api(&connection.endpoint)
        {
            continue;
        }
        let before = receiver(&connection)?;
        "openai-compatible".clone_into(&mut connection.adapter);
        store::put_setting(&mut tx, &mut connection).await?;
        sqlx::query("UPDATE credentials SET destination=? WHERE connection_id=? AND destination=?")
            .bind(receiver(&connection)?)
            .bind(&connection.id)
            .bind(before)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn editing_only_the_url_keeps_the_credential() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let change = |connection: Connection| ene_rpc::ConnectionChange {
                connection: Some(connection).into(),
                ..Default::default()
            };
            let destination = "SELECT destination FROM credentials WHERE connection_id='mcp'";
            let saved = actor
                .put_connection(change(Connection {
                    id: "mcp".into(),
                    name: "mcp".into(),
                    kind: ene_rpc::ProviderKind::McpHttp.into(),
                    endpoint: "https://one.example/mcp".into(),
                    ..Default::default()
                }))
                .await?;
            let mut tx = actor.db.begin().await?;
            let mut configured = saved;
            configured.credential_configured = true;
            store::put_setting(&mut tx, &mut configured).await?;
            sqlx::query("INSERT INTO credentials VALUES('mcp',?,'slot')")
                .bind(receiver(&configured)?)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;

            configured.endpoint = "https://two.example/mcp".into();
            let moved = actor.put_connection(change(configured)).await?;
            assert!(moved.credential_configured);
            assert_eq!(
                sqlx::query_scalar::<_, String>(destination)
                    .fetch_one(&actor.db)
                    .await?,
                receiver(&moved)?
            );

            // Changing how the key is sent is more than a URL edit.
            let mut header = moved;
            header.auth_header = "X-Api-Key".into();
            let header = actor.put_connection(change(header)).await?;
            assert!(!header.credential_configured);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn openai_connections_off_openais_api_become_compatible_and_keep_their_key() -> Result<()> {
    let state = tempfile::tempdir()?;
    let db = store::open(state.path()).await?;
    let mut tx = db.begin().await?;
    for (id, endpoint) in [
        ("local", "http://127.0.0.1:11434/v1"),
        ("official", "https://api.openai.com/v1"),
    ] {
        let mut connection = Connection {
            id: id.into(),
            name: id.into(),
            kind: ene_rpc::ProviderKind::Model.into(),
            adapter: "openai".into(),
            endpoint: endpoint.into(),
            credential_configured: true,
            enabled: true,
            ..Default::default()
        };
        store::put_setting(&mut tx, &mut connection).await?;
        sqlx::query("INSERT INTO credentials VALUES(?,?,'slot')")
            .bind(id)
            .bind(receiver(&connection)?)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    for _ in 0..2 {
        split_openai_compatible(&db).await?;
    }
    let mut conn = db.acquire().await?;
    for (id, adapter) in [("local", "openai-compatible"), ("official", "openai")] {
        let connection: Connection = store::get(&mut conn, "connection", id)
            .await?
            .expect("kept");
        assert_eq!(connection.adapter, adapter);
        let destination: String =
            sqlx::query_scalar("SELECT destination FROM credentials WHERE connection_id=?")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
        assert_eq!(destination, receiver(&connection)?, "{id}");
    }
    Ok(())
}
