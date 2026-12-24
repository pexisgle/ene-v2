//! The host's connections: what each one reaches, and what a save does to its
//! key.

use crate::{
    actor::{Actor, Host, id},
    error::{Reason, reject},
    model::provider_of,
    store,
};
use anyhow::Result;
use ene_rpc::{
    self as w, Connection,
    connection::{Credential, Target},
    mcp_server::Transport,
};
use serde_json::json;
use std::path::Path;

mod check;
mod probe;

pub(crate) use check::{check, check_endpoint};
pub(crate) use probe::probe;

/// A connection the host cannot use: it names no target, or one that reaches
/// nothing of its own.
pub(crate) fn incomplete() -> anyhow::Error {
    reject(Reason::IncompleteConnection)
}

/// Where a connection sends what it is asked: its target without what the person
/// allows of it. A change ends what was approved for it.
fn destination(connection: &Connection) -> Option<Target> {
    let mut target = connection.target.clone()?;
    if let Target::Mcp(server) = &mut target {
        server.tools.clear();
        server.trust_read_only = false;
    }
    Some(target)
}

/// The program `command` names, ready to start with `env`.
pub(crate) fn program(command: &w::Command, env: Vec<(String, String)>) -> tokio::process::Command {
    let cwd = Some(command.cwd.trim()).filter(|cwd| !cwd.is_empty());
    let mut program = ene_sidecar::process::prepare(&command.program, cwd.map(Path::new));
    program.args(&command.args).envs(env);
    program
}

/// What the key of a connection was issued for. A key is never handed to anything
/// else; an address may move, so a person who corrects a URL keeps the key.
pub(crate) fn service(connection: &Connection) -> Result<String> {
    let program = |command: &w::Command| json!(["program", command.program, command.args]);
    let service = match connection.target.as_ref().ok_or_else(incomplete)? {
        Target::Model(model) => json!(["model", model.adapter, model.plugin()]),
        Target::Mcp(server) => match server.transport.as_ref().ok_or_else(incomplete)? {
            Transport::Http(_) => json!(["mcp"]),
            Transport::Stdio(command) => program(command),
        },
        Target::Agent(command) => program(command),
    };
    Ok(service.to_string())
}

/// What a connection's tools and agent are approved as; a model is asked, never
/// approved.
pub(crate) fn receiver(connection: &Connection) -> Option<String> {
    match connection.target.as_ref()? {
        Target::Model(_) => None,
        Target::Mcp(_) => Some(format!("mcp/{}", connection.id)),
        Target::Agent(_) => Some(format!("agent/{}", connection.id)),
    }
}

/// What a save does to the connection's key.
pub(crate) enum Key {
    /// The key it has stays, while it still serves the connection.
    Keep,
    /// Its key is now in this slot of the keychain.
    Replace(String),
    /// It loses its key.
    Remove,
}

/// Saves a connection and, when one comes with it, its new key.
///
/// The keychain may wait for the person, so it is written before the actor saves
/// the record and cleared after it. Whichever way the save ends, the slot no
/// record names is discarded.
pub(crate) async fn save(host: Host, change: w::ConnectionChange) -> Result<Connection> {
    let connection = change.connection.into_option().unwrap_or_default();
    let mut written = None;
    let key = match change.secret {
        None => Key::Keep,
        Some(secret) if secret.is_empty() => Key::Remove,
        Some(secret) => {
            check::check_secret(&connection, &secret)?;
            let slot = host.credentials.store(secret).await?;
            written = Some(slot.clone());
            Key::Replace(slot)
        }
    };
    let saved = host
        .call(async move |actor| actor.save_connection(connection, key).await)
        .await;
    let (saved, unused) = match saved {
        Ok((saved, retired)) => (Ok(saved), retired),
        Err(error) => (Err(error), written),
    };
    host.credentials.discard(unused).await;
    saved
}

/// Deletes a connection and the key it had.
pub(crate) async fn delete(host: Host, id: String) -> Result<w::Empty> {
    let retired = host
        .call(async move |actor| actor.delete_connection(&id).await)
        .await?;
    host.credentials.discard(retired).await;
    Ok(w::Empty::default())
}

impl Actor {
    /// Saves a connection and which slot its key is in, in one transaction. The
    /// slot nothing names any more comes back for the caller to discard.
    pub(crate) async fn save_connection(
        &mut self,
        mut value: Connection,
        key: Key,
    ) -> Result<(Connection, Option<String>)> {
        if value.id.is_empty() {
            value.id = id();
        }
        crate::configuration::identifier(&value.id)?;
        if value.name.trim().is_empty() {
            return Err(reject(Reason::NameRequired));
        }
        check(&mut value)?;
        if value.model().is_some() {
            let (adapter, provider) = provider_of(&value)?;
            crate::settings::check(&adapter.settings(), &provider.settings)?;
        }
        let service = service(&value)?;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let stored = store::get::<Connection>(&mut tx, &value.id).await?;
        let (moved, served) = stored.as_ref().map_or((false, false), |stored| {
            (
                destination(stored) != destination(&value),
                self::service(stored).is_ok_and(|issued| issued == service),
            )
        });
        // What a server says of itself was believed of the place it was at.
        if moved && let Some(Target::Mcp(server)) = &mut value.target {
            server.trust_read_only = false;
        }
        let stored = stored.unwrap_or_default();
        value.credential = match (&key, value.credential.take()) {
            (Key::Replace(_), _) => Some(w::Empty::default().into()),
            (Key::Remove, _) => None,
            // What was issued for another service goes with it: the key the
            // keychain holds, and a variable the person did not name anew.
            (Key::Keep, Some(Credential::Keychain(kept))) if served && stored.in_keychain() => {
                Some(Credential::Keychain(kept))
            }
            (Key::Keep, Some(Credential::Env(name)))
                if served || stored.env() != Some(name.as_str()) =>
            {
                Some(Credential::Env(name))
            }
            (Key::Keep, _) => None,
        };
        let retired = if matches!(key, Key::Keep) && value.in_keychain() {
            None
        } else {
            forget_slot(&mut tx, &value.id).await?
        };
        if let Key::Replace(slot) = key {
            sqlx::query("INSERT INTO credentials(connection_id,service,slot) VALUES(?,?,?)")
                .bind(&value.id)
                .bind(service)
                .bind(slot)
                .execute(&mut *tx)
                .await?;
        }
        store::put_setting(&mut tx, &mut value).await?;
        let approved = receiver(&stored);
        if moved && let Some(receiver) = &approved {
            crate::approval::revoke(self, &mut tx, receiver, false).await?;
        }
        tx.commit().await?;
        self.reached_anew(approved).await?;
        Ok((value, retired))
    }

    /// Deletes a connection with its last check and what was approved for it.
    /// The slot its key was in comes back for the caller to discard.
    pub(crate) async fn delete_connection(&mut self, id: &str) -> Result<Option<String>> {
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let stored = store::get::<Connection>(&mut tx, id).await?;
        store::delete::<Connection>(&mut tx, id).await?;
        store::delete::<w::ConnectionCheck>(&mut tx, id).await?;
        let retired = forget_slot(&mut tx, id).await?;
        let approved = stored.as_ref().and_then(receiver);
        if let Some(receiver) = &approved {
            crate::approval::revoke(self, &mut tx, receiver, true).await?;
        }
        tx.commit().await?;
        self.reached_anew(approved).await?;
        Ok(retired)
    }

    /// Ends the session a connection was approved as `receiver` with, and tells the
    /// clients which connections, cards and rules are left.
    async fn reached_anew(&mut self, receiver: Option<String>) -> Result<()> {
        if let Some(receiver) = receiver {
            self.host.mcp.evict(&receiver);
            self.announce_snapshot().await?;
        }
        self.announce_settings().await
    }
}

/// Forgets which slot the key of a connection is in.
async fn forget_slot(db: &mut sqlx::SqliteConnection, connection: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("DELETE FROM credentials WHERE connection_id=? RETURNING slot")
            .bind(connection)
            .fetch_optional(db)
            .await?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        TestActor, TestHost, agent, answers, command, connection_to, mcp, mcp_http,
        plugin_provider, provider, selection,
    };
    use anyhow::Context as _;
    use ene_rpc::model_selection::Role;

    /// Deleting a connection treats the host's assignments as it treats a
    /// companion's: both keep naming it, and the role is refused until it is
    /// pointed somewhere that answers.
    #[tokio::test]
    async fn deleting_a_connection_leaves_the_assignments_that_named_it_alone() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let cloud = actor
            .put_connection(connection_to(
                "cloud",
                provider("openai-compatible", "https://provider.invalid/v1"),
            ))
            .await?;
        let mut companion = actor.companion("ene").await?;
        companion.models = vec![selection(Role::Synthesis, &cloud.id, "own-voice")];
        let companion = actor.put_companion(companion).await?;
        let assignments = actor
            .put_assignments(w::Assignments {
                models: vec![selection(Role::Dialogue, &cloud.id, "big")],
                ..Default::default()
            })
            .await?;

        actor.delete_connection(&cloud.id).await?;

        let kept = store::assignments(&mut *actor.db.acquire().await?).await?;
        assert_eq!(kept.models, assignments.models);
        let stored = actor.companion("ene").await?;
        assert_eq!(stored.models, companion.models);
        for role in [Role::Dialogue, Role::Synthesis] {
            let refused = actor.assigned(Some(&stored), role).await;
            assert!(refused.is_err(), "{role:?} is served by nobody now");
        }
        Ok(())
    }

    /// A connection says only what the way it is spoken to declares.
    #[tokio::test]
    async fn a_connection_holds_the_settings_its_adapter_declares() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        for (adapter, setting, taken) in [
            ("openai-compatible", ("api", "responses"), true),
            ("openai-compatible", ("api", "soap"), false),
            ("raw", ("path", "/listen"), true),
            ("anthropic", ("path", "/listen"), false),
        ] {
            let mut reached = provider(adapter, "https://harbor.example/v1");
            reached.settings = answers(&[setting]);
            let connection = Connection {
                id: String::new(),
                ..connection_to("fixture", reached)
            };
            let saved = actor.save_connection(connection, Key::Keep).await;
            assert_eq!(saved.is_ok(), taken, "{adapter} {setting:?}");
        }
        Ok(())
    }

    /// Saves `connection`, with `secret` as the key it comes with.
    async fn keep(
        host: &TestHost,
        connection: Connection,
        secret: Option<&str>,
    ) -> Result<Connection> {
        save(
            host.host.clone(),
            w::ConnectionChange {
                connection: connection.into(),
                secret: secret.map(str::to_owned),
                ..Default::default()
            },
        )
        .await
    }

    /// The keychain slot a connection's key is in, as the host recorded it.
    async fn slot(host: &TestHost, id: &str) -> Result<Option<String>> {
        let id = id.to_owned();
        host.call(async move |actor| {
            Ok(sqlx::query_scalar::<_, String>(
                "SELECT slot FROM credentials WHERE connection_id=?",
            )
            .bind(id)
            .fetch_optional(&actor.db)
            .await?)
        })
        .await
    }

    /// The record the host keeps of `id`.
    async fn record(host: &TestHost, id: &str) -> Result<Connection> {
        let id = id.to_owned();
        host.call(async move |actor| actor.connection(&id).await)
            .await
    }

    /// The same connection, reached at `url` instead.
    fn reached_at(connection: &Connection, url: &str) -> Connection {
        let mut moved = connection.clone();
        if let Some(Target::Mcp(server)) = moved.target.as_mut() {
            server.transport = Some(
                w::McpHttp {
                    url: url.into(),
                    ..Default::default()
                }
                .into(),
            );
        }
        moved
    }

    /// An MCP server started as `files` with `args`, and handed its key.
    fn stdio(args: &[&str]) -> Connection {
        let command = w::Command {
            secret_env_var: "FILES_KEY".into(),
            ..command("files", args)
        };
        connection_to("files", mcp(command))
    }

    /// A key belongs to the service that issued it, not to the place it is
    /// reached at: another URL, another name and another list of tools keep it.
    #[tokio::test]
    async fn a_key_survives_a_new_url_name_and_tool_list() -> Result<()> {
        let host = TestHost::new().await?;
        let saved = keep(
            &host,
            mcp_http("files", "https://one.example/mcp"),
            Some("key"),
        )
        .await?;
        let issued = slot(&host, &saved.id).await?.context("a slot")?;
        assert_eq!(host.credentials.key(&saved).await?, Some("key".into()));

        let mut moved = reached_at(&saved, "https://two.example/mcp");
        moved.name = "my files".into();
        if let Some(Target::Mcp(server)) = moved.target.as_mut() {
            server.tools = vec!["read".into()];
        }
        let moved = keep(&host, moved, None).await?;
        assert_eq!(
            slot(&host, &saved.id).await?,
            Some(issued),
            "the key stays in the slot it was written to"
        );
        assert_eq!(host.credentials.key(&moved).await?, Some("key".into()));
        Ok(())
    }

    /// A key is handed to the service it was issued for and to nothing else.
    #[tokio::test]
    async fn a_key_is_dropped_when_the_service_it_was_issued_for_changes() -> Result<()> {
        let host = TestHost::new().await?;
        let url = "https://harbor.example/v1";
        for (issued_for, other) in [
            // Another way to speak is another service.
            (
                connection_to("model", provider("openai-compatible", url)),
                connection_to("model", provider("anthropic", url)),
            ),
            (
                connection_to("voice", plugin_provider("voicevox", "acme", "tts")),
                connection_to("voice", plugin_provider("voicevox", "acme", "other")),
            ),
            // A command is its program and arguments.
            (stdio(&["serve"]), stdio(&["other"])),
            // A key the host's environment holds replaces the one it kept.
            (
                mcp_http("named", url),
                Connection {
                    credential: Some(Credential::Env("NAMED_KEY".into())),
                    ..mcp_http("named", url)
                },
            ),
        ] {
            let saved = keep(&host, issued_for, Some("key")).await?;
            let issued = slot(&host, &saved.id).await?.context("a slot")?;
            let changed = Connection {
                id: saved.id,
                revision: saved.revision,
                credential: other.credential.clone().or(saved.credential),
                ..other
            };
            let changed = keep(&host, changed, None).await?;
            assert!(!changed.in_keychain(), "{changed:?}");
            assert_eq!(slot(&host, &changed.id).await?, None);
            assert!(host.credentials.read(&issued).await.is_err());
        }
        Ok(())
    }

    /// A job that still holds the connection from before a service change is
    /// not served by the key the new one was saved with.
    #[tokio::test]
    async fn a_job_holding_an_older_connection_does_not_get_the_new_key() -> Result<()> {
        let host = TestHost::new().await?;
        let before = keep(
            &host,
            mcp_http("files", "https://files.example/mcp"),
            Some("one"),
        )
        .await?;
        let moved = Connection {
            revision: before.revision,
            ..stdio(&["serve"])
        };
        let after = keep(&host, moved, Some("two")).await?;
        assert_eq!(after.id, before.id);
        assert_eq!(host.credentials.key(&after).await?, Some("two".into()));
        assert!(
            host.credentials.key(&before).await.is_err(),
            "the earlier service is not served by the later key"
        );
        Ok(())
    }

    /// A save that states an empty key takes the stored one away.
    #[tokio::test]
    async fn an_empty_key_takes_the_stored_one_away() -> Result<()> {
        let host = TestHost::new().await?;
        let saved = keep(
            &host,
            mcp_http("files", "https://files.example/mcp"),
            Some("key"),
        )
        .await?;
        let issued = slot(&host, &saved.id).await?.context("a slot")?;
        let cleared = keep(&host, saved.clone(), Some("")).await?;
        assert!(!cleared.in_keychain());
        assert!(slot(&host, &cleared.id).await?.is_none(), "the row goes");
        assert!(
            host.credentials.read(&issued).await.is_err(),
            "the slot goes"
        );
        Ok(())
    }

    /// A save that fails leaves the record, the key and the keychain as they
    /// were, and writes no slot of its own.
    #[tokio::test]
    async fn a_failed_save_changes_nothing() -> Result<()> {
        let host = TestHost::new().await?;
        let saved = keep(
            &host,
            mcp_http("files", "https://files.example/mcp"),
            Some("one"),
        )
        .await?;
        let issued = slot(&host, &saved.id).await?.context("a slot")?;

        // A save over a revision that moved on is refused.
        let mut stale = reached_at(&saved, "https://other.example/mcp");
        stale.revision = saved.revision - 1;
        let refused = keep(&host, stale, Some("two")).await;
        assert!(refused.is_err(), "a save over a newer revision is refused");

        let record = record(&host, &saved.id).await?;
        assert_eq!(record.name, saved.name);
        assert_eq!(record.revision, saved.revision);
        assert_eq!(slot(&host, &saved.id).await?, Some(issued.clone()));
        assert_eq!(host.credentials.read(&issued).await?, "one");
        assert_eq!(host.credentials.key(&record).await?, Some("one".into()));
        Ok(())
    }

    /// One save, one revision: a key saved with its connection raises the
    /// revision of what was stored by one.
    #[tokio::test]
    async fn saving_a_key_raises_the_revision_by_one() -> Result<()> {
        let host = TestHost::new().await?;
        let saved = keep(&host, mcp_http("files", "https://files.example/mcp"), None).await?;
        let keyed = keep(&host, saved.clone(), Some("key")).await?;
        assert_eq!(keyed.revision, saved.revision + 1);
        assert!(keyed.in_keychain());
        assert_eq!(
            record(&host, &saved.id).await?.revision,
            keyed.revision,
            "the record was written once"
        );
        Ok(())
    }

    /// A command's key is handed over in the variable it names, and one that names
    /// none takes no key.
    #[tokio::test]
    async fn an_agent_gets_its_key_in_the_variable_it_names() -> Result<()> {
        let host = TestHost::new().await?;
        let mut connection = agent("harness", "opencode", &["serve"]);
        assert!(keep(&host, connection.clone(), Some("key")).await.is_err());
        if let Some(Target::Agent(command)) = connection.target.as_mut() {
            command.secret_env_var = "OPENCODE_KEY".into();
        }
        let saved = keep(&host, connection, Some("key")).await?;
        let command = saved.agent().context("an agent")?;
        let env = host.credentials.environment(&saved, command).await?;
        assert_eq!(env, [("OPENCODE_KEY".to_owned(), "key".to_owned())]);
        Ok(())
    }
}
