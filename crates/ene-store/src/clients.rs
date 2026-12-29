//! Paired devices (`clients`), storing the token hash, roles and node
//! enabled switch in one normalized row so pairing, authentication and
//! revocation are single-row atomic operations.

use crate::db::{CoreStore, Result, RowExt, StoreError, db_int, optional_query, other};
use ene_domain::id::ClientId;
use ene_domain::types::ClientRole;
use rusqlite::{Connection, TransactionBehavior, params};

/// A paired device to insert or replace on re-pairing.
#[derive(Clone, Debug)]
pub struct NewClient {
    /// The device's stable id.
    pub client_id: ClientId,
    /// The lowercase hex SHA-256 of the bearer token.
    pub token_sha256: String,
    /// The display name the device paired with.
    pub label: String,
    /// The roles granted to this device.
    pub roles: Vec<ClientRole>,
    /// RFC 3339 timestamp when this device was paired.
    pub paired_at: String,
}

/// One paired device as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredClient {
    /// The device's stable id.
    pub client_id: ClientId,
    /// The lowercase hex SHA-256 of the bearer token.
    pub token_sha256: String,
    /// The display name the device paired with.
    pub label: String,
    /// The roles granted to this device.
    pub roles: Vec<ClientRole>,
    /// Whether this device's node role is enabled for tool publication.
    pub node_enabled: bool,
    /// Optimistic lock revision for `node_enabled`.
    pub node_revision: u64,
    /// Optimistic lock revision for the client row itself.
    pub revision: u64,
    /// RFC 3339 timestamp when this device was paired.
    pub paired_at: String,
    /// RFC 3339 timestamp when this row was last updated.
    pub updated_at: String,
}

const CLIENT_COLUMNS: &str = "client_id, token_sha256, label, roles_json, node_enabled,
    node_revision, revision, paired_at, updated_at";

fn decode_client(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredClient> {
    let roles_json: String = row.get("roles_json")?;
    let roles: Vec<ClientRole> = serde_json::from_str(&roles_json).unwrap_or_default();
    Ok(StoredClient {
        client_id: ClientId::from(row.get::<_, String>("client_id")?),
        token_sha256: row.get("token_sha256")?,
        label: row.get("label")?,
        roles,
        node_enabled: row.get::<_, i64>("node_enabled")? != 0,
        node_revision: row.count("node_revision")?,
        revision: row.count("revision")?,
        paired_at: row.get("paired_at")?,
        updated_at: row.get("updated_at")?,
    })
}

impl CoreStore {
    /// Inserts or re-pairs one device atomically, replacing its token hash
    /// while keeping its `node_enabled` switch and `node_revision` intact.
    pub async fn upsert_client(&self, client: &NewClient) -> Result<StoredClient> {
        let client_id = client.client_id.as_str().to_owned();
        let token_sha256 = client.token_sha256.clone();
        let label = client.label.clone();
        let roles_json = serde_json::to_string(&client.roles)?;
        let paired_at = client.paired_at.clone();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO clients (
                     client_id, token_sha256, label, roles_json,
                     node_enabled, node_revision, revision, paired_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, 1, 0, 1, ?5, ?5)
                 ON CONFLICT (client_id) DO UPDATE SET
                   token_sha256 = excluded.token_sha256,
                   label = excluded.label,
                   roles_json = excluded.roles_json,
                   revision = clients.revision + 1,
                   paired_at = excluded.paired_at,
                   updated_at = excluded.updated_at",
                params![client_id, token_sha256, label, roles_json, paired_at],
            )?;
            let stored = read_client(&tx, &client_id)?
                .ok_or_else(|| other(anyhow::anyhow!("client {client_id} was not stored")))?;
            tx.commit()?;
            Ok(stored)
        })
        .await
    }

    /// Finds the paired device owning `token_sha256`, in one indexed lookup.
    pub async fn find_client_by_token_hash(
        &self,
        token_sha256: &str,
    ) -> Result<Option<StoredClient>> {
        let hash = token_sha256.to_owned();
        self.read(move |connection| {
            optional_query(
                connection,
                &format!("SELECT {CLIENT_COLUMNS} FROM clients WHERE token_sha256 = ?1"),
                params![hash],
                decode_client,
            )
        })
        .await
    }

    /// Reads one paired device by id.
    pub async fn get_client(&self, client_id: &ClientId) -> Result<Option<StoredClient>> {
        let id = client_id.as_str().to_owned();
        self.read(move |connection| read_client(connection, &id))
            .await
    }

    /// Lists every paired device in id order.
    pub async fn list_clients(&self) -> Result<Vec<StoredClient>> {
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {CLIENT_COLUMNS} FROM clients ORDER BY client_id"
            ))?;
            let rows = statement
                .query_map([], decode_client)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// Removes one paired device; removing an unknown device succeeds.
    pub async fn delete_client(&self, client_id: &ClientId) -> Result<()> {
        let id = client_id.as_str().to_owned();
        self.write(move |connection| {
            connection.execute("DELETE FROM clients WHERE client_id = ?1", params![id])?;
            Ok(())
        })
        .await
    }

    /// Updates `node_enabled` with optimistic locking on `node_revision`.
    pub async fn set_client_node_enabled(
        &self,
        client_id: &ClientId,
        enabled: bool,
        expected_node_revision: u64,
        now: &str,
    ) -> Result<u64> {
        let id = client_id.as_str().to_owned();
        let now = now.to_owned();
        let expected = db_int(expected_node_revision, "node_revision")?;
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let updated = tx.execute(
                "UPDATE clients
                 SET node_enabled = ?1, node_revision = node_revision + 1, updated_at = ?2
                 WHERE client_id = ?3 AND node_revision = ?4",
                params![i64::from(enabled), now, id, expected],
            )?;
            if updated == 1 {
                tx.commit()?;
                return Ok(expected_node_revision + 1);
            }
            let actual = optional_query(
                &tx,
                "SELECT node_revision FROM clients WHERE client_id = ?1",
                params![id],
                |row| row.count("node_revision"),
            )?;
            match actual {
                None => Err(StoreError::NotFound(format!("client {id}"))),
                Some(actual) => Err(StoreError::RevisionMismatch {
                    expected: expected_node_revision,
                    actual: Some(actual),
                }),
            }
        })
        .await
    }
}

fn read_client(connection: &Connection, client_id: &str) -> Result<Option<StoredClient>> {
    optional_query(
        connection,
        &format!("SELECT {CLIENT_COLUMNS} FROM clients WHERE client_id = ?1"),
        params![client_id],
        decode_client,
    )
}
