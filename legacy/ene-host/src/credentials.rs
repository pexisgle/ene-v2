//! The secrets the host keeps for what it connects to: a connection's key, and
//! what a person filled in for a plugin.
//!
//! A secret is written once, to a slot of its own in the keychain, and a record
//! names the slot. Replacing a secret is then one change of that record: the new
//! slot is written before it, and the old one is discarded after it.

use crate::{actor::id, connection, error::ApiError, keyring::Keychain};
use anyhow::Result;
use connectrpc::ErrorCode;
use ene_rpc::{self as w, Connection};
use parking_lot::Mutex;
use sqlx::SqlitePool;
use std::{collections::HashMap, sync::Arc};

#[derive(Clone)]
pub(crate) struct Credentials {
    db: SqlitePool,
    keychain: Keychain,
    /// The secrets already read, by slot, so the keychain is asked once rather
    /// than once per request.
    read: Arc<Mutex<HashMap<String, String>>>,
}

impl Credentials {
    pub(crate) fn new(db: SqlitePool, keychain: Keychain) -> Self {
        Self {
            db,
            keychain,
            read: Arc::default(),
        }
    }

    /// Keeps `secret` in a new slot, for a record to name.
    pub(crate) async fn store(&self, secret: String) -> Result<String> {
        let slot = id();
        self.keychain.set(slot.clone(), Some(secret)).await?;
        Ok(slot)
    }

    /// The secret in `slot`.
    pub(crate) async fn read(&self, slot: &str) -> Result<String> {
        if let Some(secret) = self.read.lock().get(slot) {
            return Ok(secret.clone());
        }
        let secret = self.keychain.get(slot.to_owned()).await?;
        self.read.lock().insert(slot.to_owned(), secret.clone());
        Ok(secret)
    }

    /// Removes the slots no record names any more. One that cannot be removed is
    /// only reported: nothing reads it again.
    pub(crate) async fn discard(&self, slots: impl IntoIterator<Item = String>) {
        for slot in slots {
            self.read.lock().remove(&slot);
            if let Err(error) = self.keychain.set(slot, None).await {
                tracing::warn!(%error, "an unused secret stays in the keychain");
            }
        }
    }

    /// The key `connection` authenticates with, or none when it names no key.
    pub(crate) async fn key(&self, connection: &Connection) -> Result<Option<String>> {
        if let Some(name) = connection.env() {
            return std::env::var(name).map(Some).map_err(|_| {
                ApiError(
                    ErrorCode::Unauthenticated,
                    "configured environment credential is missing".into(),
                )
                .into()
            });
        }
        if !connection.in_keychain() {
            return Ok(None);
        }
        // A key is only handed to the service it was issued for: a job may still
        // hold the connection from before a person edited it.
        let slot = sqlx::query_scalar::<_, String>(
            "SELECT slot FROM credentials WHERE connection_id=? AND service=?",
        )
        .bind(&connection.id)
        .bind(connection::service(connection)?)
        .fetch_optional(&self.db)
        .await?
        .ok_or(ApiError(
            ErrorCode::Unauthenticated,
            "credential does not match its provider".into(),
        ))?;
        self.read(&slot).await.map(Some)
    }

    /// The environment `command` is started with: its own variables, and the key
    /// of `connection` in the one it names.
    pub(crate) async fn environment(
        &self,
        connection: &Connection,
        command: &w::Command,
    ) -> Result<Vec<(String, String)>> {
        let mut env: Vec<_> = command.env.clone().into_iter().collect();
        let variable = command.secret_env_var.trim();
        if !variable.is_empty()
            && let Some(key) = self.key(connection).await?
        {
            env.push((variable.to_owned(), key));
        }
        Ok(env)
    }
}
