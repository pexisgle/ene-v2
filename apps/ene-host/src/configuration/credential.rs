use crate::{
    actor::{Actor, Host, id},
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_rpc as w;
use std::path::Path;
#[cfg(test)]
use tokio::sync::oneshot;

pub(crate) async fn set(host: Host, request: w::CredentialChange) -> Result<w::Empty> {
    set_with(host, request, crate::keyring::set_secret).await
}

async fn set_with(
    host: Host,
    request: w::CredentialChange,
    mut write: impl FnMut(&Path, &str, Option<&str>) -> Result<()> + Send + 'static,
) -> Result<w::Empty> {
    if request
        .secret
        .as_ref()
        .is_some_and(|secret| secret.is_empty() || secret.len() > 4096)
    {
        return Err(invalid("invalid credential length"));
    }
    let connection_id = request.connection_id;
    let state = host
        .call({
            let connection_id = connection_id.clone();
            move |actor| {
                Box::pin(async move {
                    let connection = actor.connection(&connection_id).await?;
                    if connection.credential_env.is_some()
                        || (connection.kind == w::ProviderKind::McpStdio
                            && connection.secret_env_var.trim().is_empty())
                    {
                        return Err(invalid(
                            "this provider does not accept a keychain credential",
                        ));
                    }
                    Ok(actor.state.clone())
                })
            }
        })
        .await?;
    super::staged(
        move || {
            let slot = request.secret.as_ref().map(|_| id());
            if let Some(account) = slot.as_deref() {
                write(&state, account, request.secret.as_deref())?;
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
                    let retired = publish(actor, &connection_id, slot).await?;
                    let _closed = accept.send(retired);
                    Ok(w::Empty::default())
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
) -> Result<Option<String>> {
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut connection = store::get::<w::Connection>(&mut tx, "connection", connection_id)
        .await?
        .ok_or_else(|| missing("provider not found"))?;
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
    Ok(retired)
}

#[cfg(test)]
#[tokio::test]
async fn a_slow_keychain_write_keeps_edits_made_meanwhile_and_retires_the_old_slot() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let mut tx = actor.db.begin().await?;
            let mut connection = w::Connection {
                id: "provider".into(),
                ..Default::default()
            };
            store::put_setting(&mut tx, &mut connection).await?;
            tx.commit().await?;
            Ok(())
        })
    })
    .await?;
    let request = w::CredentialChange {
        connection_id: "provider".into(),
        secret: Some("test".into()),
        ..Default::default()
    };
    let (started, slot) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    let mut pause = Some((started, release));
    let write = tokio::spawn(set_with(
        host.clone(),
        request.clone(),
        move |state, account, secret| {
            let slot = state.join(account);
            if let Some(secret) = secret {
                std::fs::write(&slot, secret)?;
                if let Some((started, release)) = pause.take() {
                    let _closed = started.send(slot);
                    release.blocking_recv()?;
                }
            } else {
                std::fs::remove_file(slot)?;
            }
            Ok(())
        },
    ));
    let slot = slot.await?;
    // The actor stays free while the keychain is busy.
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        host.call(|actor| {
            Box::pin(async move {
                let mut tx = actor.db.begin().await?;
                let mut updated = actor.connection("provider").await?;
                updated.name = "updated during keychain access".into();
                store::put_setting(&mut tx, &mut updated).await?;
                tx.commit().await?;
                Ok(())
            })
        }),
    )
    .await??;
    let _closed = resume.send(());
    write.await??;
    let connection = host
        .call(|actor| Box::pin(async move { actor.connection("provider").await }))
        .await?;
    assert_eq!(connection.name, "updated during keychain access");
    assert!(connection.credential_configured);
    assert!(slot.exists());

    let cleared = w::CredentialChange {
        secret: None,
        ..request
    };
    set_with(host.clone(), cleared, |state, account, secret| {
        assert!(secret.is_none(), "clearing writes no secret");
        Ok(std::fs::remove_file(state.join(account))?)
    })
    .await?;
    assert!(!slot.exists());
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
