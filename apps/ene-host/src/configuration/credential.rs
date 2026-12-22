use crate::{
    actor::{Actor, Host, id},
    error::invalid,
    store,
};
use anyhow::Result;
use ene_rpc as w;
use std::path::Path;

/// Saves a connection and, when `secret` is set, its API key: the key goes to
/// a new keychain slot first, then the connection and the slot are saved in
/// one step on the actor. When that step fails the new slot is removed and
/// everything stays as it was; when it succeeds the old slot is removed.
pub(crate) async fn put(host: Host, change: w::ConnectionChange) -> Result<w::Connection> {
    put_with(host, change, crate::keyring::set_secret).await
}

async fn put_with(
    host: Host,
    change: w::ConnectionChange,
    mut write: impl FnMut(&Path, &str, Option<&str>) -> Result<()> + Send + 'static,
) -> Result<w::Connection> {
    let connection = change.connection.into_option().unwrap_or_default();
    let Some(secret) = change.secret else {
        return host
            .call(move |actor| Box::pin(actor.put_connection(connection)))
            .await;
    };
    if secret.len() > 4096 {
        return Err(invalid("invalid credential length"));
    }
    if connection.credential_env.is_some()
        || (connection.kind == w::ProviderKind::McpStdio
            && connection.secret_env_var.trim().is_empty())
    {
        return Err(invalid(
            "this provider does not accept a keychain credential",
        ));
    }
    let state = host
        .call(|actor| Box::pin(async { Ok(actor.state.clone()) }))
        .await?;
    super::staged(
        move || {
            let slot = (!secret.is_empty()).then(id);
            if let Some(account) = slot.as_deref() {
                write(&state, account, Some(&secret))?;
            }
            Ok((slot.clone(), slot, move |retired: String| {
                if write(&state, &retired, None).is_err() {
                    tracing::warn!("unreferenced credential could not be removed from keychain");
                }
            }))
        },
        async move |slot, accept| {
            host.call(move |actor| {
                Box::pin(async move {
                    let saved = actor.put_connection(connection).await?;
                    let (saved, retired) = publish(actor, &saved.id, slot).await?;
                    let _closed = accept.send(retired);
                    Ok(saved)
                })
            })
            .await
        },
    )
    .await
}

/// Points the connection at its new keychain slot and returns the slot it
/// replaced. The connection is read again here, so an edit made while the
/// keychain was busy is kept.
async fn publish(
    actor: &mut Actor,
    connection_id: &str,
    slot: Option<String>,
) -> Result<(w::Connection, Option<String>)> {
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut connection = store::get::<w::Connection>(&mut tx, "connection", connection_id)
        .await?
        .ok_or_else(|| crate::error::reject(ene_rpc::ErrorReason::ProviderNotFound))?;
    connection.credential_configured = slot.is_some();
    store::put_setting(&mut tx, &mut connection).await?;
    let retired = sqlx::query_scalar::<_, String>(
        "DELETE FROM credentials WHERE connection_id=? RETURNING slot",
    )
    .bind(&connection.id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(slot) = slot {
        let destination = crate::model::receiver(&connection)?;
        sqlx::query("INSERT INTO credentials VALUES(?,?,?)")
            .bind(&connection.id)
            .bind(destination)
            .bind(slot)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    // The keychain slot behind the connection changed.
    actor.models.forget_credential(&connection.id);
    actor.models.mcp.evict(&connection.id).await;
    Ok((connection, retired))
}

#[cfg(test)]
#[tokio::test]
async fn a_key_saved_with_its_connection_replaces_the_old_slot_and_a_stale_save_leaves_none()
-> Result<()> {
    let state = tempfile::tempdir()?;
    let host = crate::testing::TestHost::on(state).await?;
    let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let keychain = |written: std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
        move |state: &Path, account: &str, secret: Option<&str>| {
            let slot = state.join(account);
            match secret {
                Some(secret) => {
                    std::fs::write(&slot, secret)?;
                    written
                        .lock()
                        .map_err(|_| anyhow::anyhow!("lock"))?
                        .push(account.into());
                }
                None => std::fs::remove_file(slot)?,
            }
            Ok(())
        }
    };
    let change = |connection: w::Connection, secret: &str| w::ConnectionChange {
        connection: connection.into(),
        secret: Some(secret.into()),
        ..Default::default()
    };
    let fresh = w::Connection {
        name: "provider".into(),
        kind: w::ProviderKind::McpHttp.into(),
        endpoint: "https://files.example/mcp".into(),
        ..Default::default()
    };
    let first = put_with(
        host.host.clone(),
        change(fresh, "one"),
        keychain(written.clone()),
    )
    .await?;
    assert!(first.credential_configured);
    let second = put_with(
        host.host.clone(),
        change(first.clone(), "two"),
        keychain(written.clone()),
    )
    .await?;
    let slots: Vec<String> = written.lock().map_err(|_| anyhow::anyhow!("lock"))?.clone();
    assert!(
        !host.state().join(&slots[0]).exists(),
        "the old slot is removed"
    );
    assert_eq!(
        std::fs::read_to_string(host.state().join(&slots[1]))?,
        "two"
    );

    let stale = put_with(
        host.host.clone(),
        change(first, "three"),
        keychain(written.clone()),
    )
    .await;
    assert!(stale.is_err(), "a save over a newer revision is refused");
    let slots: Vec<String> = written.lock().map_err(|_| anyhow::anyhow!("lock"))?.clone();
    assert!(
        !host.state().join(&slots[2]).exists(),
        "the refused key is removed"
    );
    assert!(host.state().join(&slots[1]).exists());

    put_with(
        host.host.clone(),
        change(second, ""),
        keychain(written.clone()),
    )
    .await?;
    assert!(
        !host.state().join(&slots[1]).exists(),
        "an empty key clears it"
    );
    host.stop().await?;
    Ok(())
}
