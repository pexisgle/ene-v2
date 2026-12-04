use crate::{
    actor::{Actor, Host, id},
    error::{conflict, invalid},
    store,
};
use anyhow::Result;
use ene_rpc as w;
use std::path::Path;
#[cfg(test)]
use tokio::sync::oneshot;

pub(crate) async fn set(
    host: Host,
    receipt_key: [u8; 32],
    request: w::CredentialChange,
) -> Result<w::Empty> {
    set_with(host, receipt_key, request, crate::keyring::set_secret).await
}

async fn set_with(
    host: Host,
    receipt_key: [u8; 32],
    request: w::CredentialChange,
    mut write: impl FnMut(&Path, &str, Option<&str>) -> Result<()> + Send + 'static,
) -> Result<w::Empty> {
    let key = store::key(request.mutation.as_option())?.clone();
    if request
        .secret
        .as_ref()
        .is_some_and(|secret| secret.is_empty() || secret.len() > 4096)
    {
        return Err(invalid("invalid credential length"));
    }
    let hash = hex::encode(ene_core::digest::hmac_sha256(
        &receipt_key,
        &serde_json::to_vec(&("set_credential", &request))?,
    )?);
    let connection_id = request.connection_id;
    let prepared = host
        .call({
            let key = key.clone();
            let hash = hash.clone();
            move |actor| {
                Box::pin(async move {
                    if store::replay::<w::Empty>(
                        &mut *actor.db.acquire().await?,
                        &key.request_key,
                        &hash,
                    )
                    .await?
                    .is_some()
                    {
                        return Ok(None);
                    }
                    let mut connection = actor.connection(&connection_id).await?;
                    connection.provider_auth_identity =
                        super::providers::authority(&mut *actor.db.acquire().await?, &connection)
                            .await?;
                    if connection.revision != key.revision {
                        return Err(conflict("provider changed"));
                    }
                    if connection.credential_env.is_some()
                        || (connection.kind == w::ProviderKind::McpStdio
                            && connection.secret_env_var.trim().is_empty())
                    {
                        return Err(invalid(
                            "this provider does not accept a keychain credential",
                        ));
                    }
                    Ok(Some((actor.state.clone(), connection)))
                })
            }
        })
        .await?;
    let Some((state, connection)) = prepared else {
        return Ok(w::Empty::default());
    };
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
                    let retired = publish(actor, connection, key, &hash, slot).await?;
                    let _closed = accept.send(retired);
                    Ok(w::Empty::default())
                })
            })
            .await
        },
    )
    .await
}

async fn publish(
    actor: &mut Actor,
    mut connection: w::Connection,
    key: w::Mutation,
    hash: &str,
    slot: Option<String>,
) -> Result<Option<String>> {
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    if store::replay::<w::Empty>(&mut tx, &key.request_key, hash)
        .await?
        .is_some()
    {
        return Ok(slot);
    }
    if connection.provider_auth_identity
        != super::providers::authority(&mut tx, &connection).await?
    {
        return Err(conflict("provider changed while saving credential"));
    }
    connection.credential_configured = slot.is_some();
    store::put_setting(&mut tx, key.revision, &mut connection).await?;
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
    store::acknowledge(&mut tx, &key.request_key, hash, &w::Empty::default()).await?;
    tx.commit().await?;
    actor.models.mcp.evict(&connection.id).await;
    Ok(retired)
}

#[cfg(test)]
#[tokio::test]
async fn a_slow_keychain_write_allows_updates_and_retires_the_obsolete_slot() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    let connection = host
        .call(|actor| {
            Box::pin(async move {
                let mut tx = actor.db.begin().await?;
                let mut connection = w::Connection {
                    id: "provider".into(),
                    ..Default::default()
                };
                store::put_setting(&mut tx, 0, &mut connection).await?;
                tx.commit().await?;
                Ok(connection)
            })
        })
        .await?;
    let mut request = w::CredentialChange {
        mutation: Some(w::Mutation {
            request_key: "waiting-keychain".into(),
            revision: connection.revision,
            ..Default::default()
        })
        .into(),
        connection_id: connection.id.clone(),
        secret: Some("test".into()),
        ..Default::default()
    };
    let (started, slot) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    let mut pause = Some((started, release));
    let write = tokio::spawn(set_with(
        host.clone(),
        [1; 32],
        request.clone(),
        move |state, account, secret| {
            let slot = state.join(account);
            if let Some(secret) = secret {
                std::fs::write(&slot, secret)?;
                let (started, release) = pause.take().expect("a single staged write");
                let _closed = started.send(slot);
                release.blocking_recv()?;
            } else {
                std::fs::remove_file(slot)?;
            }
            Ok(())
        },
    ));
    let slot = slot.await?;
    assert!(slot.exists());
    let revision = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        host.call(move |actor| {
            Box::pin(async move {
                let mut tx = actor.db.begin().await?;
                let mut updated = connection;
                updated.name = "updated during keychain access".into();
                store::put_setting(&mut tx, updated.revision, &mut updated).await?;
                tx.commit().await?;
                Ok(updated.revision)
            })
        }),
    )
    .await??;
    let _closed = resume.send(());
    assert!(write.await?.is_err());
    assert!(!slot.exists());

    request.mutation.as_option_mut().unwrap().revision = revision;
    set_with(host.clone(), [1; 32], request.clone(), |_, _, _| Ok(())).await?;
    let never_write =
        |_: &Path, _: &str, _: Option<&str>| anyhow::bail!("unexpected keychain write");
    set_with(host.clone(), [1; 32], request.clone(), never_write).await?;
    request.secret = Some("different".into());
    let error = set_with(host.clone(), [1; 32], request, never_write)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "request key already used");
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
