//! The scopes a person allowed: for the work session at hand, or until they
//! take them back.
//!
//! An answer on a confirmation card allows a *scope*, never one argument list:
//! a folder, a command program, an app or an MCP server. A scope that lasts is
//! saved in the plugin's own KV and can be listed and removed from the settings
//! screen ([work](docs/design/work.md) 3-2, [api](docs/api.md) 3-6).
//!
//! Two limits hold here:
//!
//! - A scope covers ordinary calls only. An escalated call — a send, a broad
//!   delete, an external tool — is passed by a scope that *names* it, which
//!   only a lasting grant on that very operation can do.
//! - Session grants are bounded: the [`SESSIONS_KEPT`] most recently used work
//!   sessions keep theirs, and the rest are forgotten.

use std::collections::{BTreeMap, BTreeSet};

use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use serde_json::Value;

use crate::ApprovalPlugin;
use crate::shape::{Shape, path_under};
use crate::shell::program_name;

/// The KV prefix a grant that outlives a work session is saved under.
pub(crate) const GRANT_PREFIX: &str = "grants/";

/// The action that lists the grants that last.
pub(crate) const LIST_ACTION: &str = "grants.list";

/// The action that removes one of them.
pub(crate) const DELETE_ACTION: &str = "grants.delete";

/// How many work sessions keep their grants in memory.
const SESSIONS_KEPT: usize = 64;

/// The broad scope an answer allows, so later calls in it cost no model call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GrantKind {
    /// A folder: a file operation on a path inside it.
    Dir,
    /// A command program, e.g. `git`, or a named operation, e.g. `git push`.
    Command,
    /// One application a screen operation drives.
    App,
    /// One MCP server's ordinary tools.
    Server,
    /// One named tool, e.g. one tool of one MCP server.
    Tool,
}

impl GrantKind {
    /// The name this kind is saved under.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::Command => "command",
            Self::App => "app",
            Self::Server => "server",
            Self::Tool => "tool",
        }
    }

    /// The kind a saved grant's key names, when it names one this build knows.
    fn parse(text: &str) -> Option<Self> {
        match text {
            "dir" => Some(Self::Dir),
            "command" => Some(Self::Command),
            "app" => Some(Self::App),
            "server" => Some(Self::Server),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }
}

/// One scope an answer grants, and how long it lasts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewGrant {
    pub(crate) session: String,
    pub(crate) kind: GrantKind,
    pub(crate) value: String,
    pub(crate) permanent: bool,
}

/// The scopes the person allowed, of every kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Scopes {
    held: BTreeMap<GrantKind, BTreeSet<String>>,
}

impl Scopes {
    /// Adds one scope. Returns whether it was new.
    fn insert(&mut self, kind: GrantKind, value: &str) -> bool {
        self.held
            .entry(kind)
            .or_default()
            .insert(value.trim().to_owned())
    }

    /// Drops one scope. Returns whether it was there.
    fn remove(&mut self, kind: GrantKind, value: &str) -> bool {
        self.held.entry(kind).or_default().remove(value.trim())
    }

    /// Every value of one kind.
    fn of(&self, kind: GrantKind) -> impl Iterator<Item = &String> {
        self.held.get(&kind).into_iter().flatten()
    }

    /// Whether one allowed scope covers this ordinary call.
    ///
    /// A command program never covers a chained or hidden command line: `git`
    /// allows `git status` and `git commit`, never `git status && git push`,
    /// which the naming check above has to settle.
    fn covers(&self, shape: &Shape) -> bool {
        self.folders_cover(shape)
            || self.program_covers(shape)
            || self
                .of(GrantKind::App)
                .any(|app| !shape.app.is_empty() && app.eq_ignore_ascii_case(&shape.app))
            || self.of(GrantKind::Server).any(|server| {
                shape.names_its_server() && server.eq_ignore_ascii_case(&shape.server)
            })
            || self
                .of(GrantKind::Tool)
                .any(|tool| tool.eq_ignore_ascii_case(&shape.operand()))
    }

    /// Whether a lasting scope names this escalated call.
    fn names(&self, shape: &Shape) -> bool {
        if self
            .of(GrantKind::Tool)
            .any(|name| name.eq_ignore_ascii_case(&shape.operand()))
        {
            return true;
        }
        self.of(GrantKind::Command)
            .any(|name| crate::actions::names(name, &shape.command))
    }

    /// Whether every path the call names sits in one granted folder.
    ///
    /// A folder is only ever a place for files, so it covers a file operation
    /// and nothing else: `make install` in a granted folder is still a command
    /// nobody allowed.
    fn folders_cover(&self, shape: &Shape) -> bool {
        shape.file_operation()
            && !shape.paths.is_empty()
            && shape.paths.iter().all(|path| {
                self.of(GrantKind::Dir)
                    .any(|folder| path_under(path, folder))
            })
    }

    /// Whether one granted program is the program this plain command runs.
    fn program_covers(&self, shape: &Shape) -> bool {
        if shape.opaque() || shape.parsed.chained {
            return false;
        }
        shape.program().is_some_and(|program| {
            self.of(GrantKind::Command)
                .any(|name| program_name(name) == program.name)
        })
    }
}

/// Every scope the person allowed, by work session plus the ones that last.
#[derive(Debug, Default)]
pub(crate) struct Grants {
    sessions: BTreeMap<String, Held>,
    permanent: Scopes,
    /// Counts the uses of the sessions, so the least recently used one is the
    /// one forgotten first.
    clock: u64,
}

/// One work session's grants, and when they were last used.
#[derive(Debug)]
struct Held {
    scopes: Scopes,
    used: u64,
}

impl Grants {
    /// Adds one scope, to one work session or to every future call.
    fn insert(&mut self, session: &str, kind: GrantKind, value: &str, permanent: bool) -> bool {
        if permanent {
            return self.permanent.insert(kind, value);
        }
        self.clock += 1;
        let used = self.clock;
        let held = self
            .sessions
            .entry(session.to_owned())
            .or_insert_with(|| Held {
                scopes: Scopes::default(),
                used,
            });
        held.used = used;
        let inserted = held.scopes.insert(kind, value);
        self.forget_old_sessions();
        inserted
    }

    /// Forgets one lasting scope.
    fn remove(&mut self, kind: GrantKind, value: &str) -> bool {
        self.permanent.remove(kind, value)
    }

    /// Whether a scope the person allowed covers this ordinary call.
    fn covers(&mut self, session: &str, shape: &Shape) -> bool {
        if self.permanent.covers(shape) {
            return true;
        }
        self.clock += 1;
        let used = self.clock;
        match self.sessions.get_mut(session) {
            Some(held) => {
                held.used = used;
                held.scopes.covers(shape)
            }
            None => false,
        }
    }

    /// Whether a lasting scope names this escalated call.
    fn names(&self, shape: &Shape) -> bool {
        self.permanent.names(shape)
    }

    /// Forgets the least recently used work sessions past the limit.
    fn forget_old_sessions(&mut self) {
        while self.sessions.len() > SESSIONS_KEPT {
            let oldest = self
                .sessions
                .iter()
                .min_by_key(|(_, held)| held.used)
                .map(|(session, _)| session.clone());
            match oldest {
                Some(session) => {
                    self.sessions.remove(&session);
                }
                None => break,
            }
        }
    }
}

impl ApprovalPlugin {
    /// Saves one scope: in memory at once, and in the plugin's KV too when it
    /// outlives the work session.
    pub(crate) async fn record_grant(&self, grant: &NewGrant) {
        let _writing = self.grant_writes.lock().await;
        let inserted =
            self.grants
                .lock()
                .insert(&grant.session, grant.kind, &grant.value, grant.permanent);
        if !grant.permanent || !inserted {
            return;
        }
        let Ok(context) = self.host() else {
            return;
        };
        if let Err(error) = save(context.as_ref(), grant.kind, &grant.value).await {
            tracing::warn!(%error, "an approval grant could not be saved");
        }
    }

    /// Whether a scope the person allowed covers this ordinary call.
    pub(crate) fn covers_grant(&self, session: &str, shape: &Shape) -> bool {
        self.grants.lock().covers(session, shape)
    }

    /// Whether a lasting grant names this escalated call.
    pub(crate) fn granted_operation(&self, shape: &Shape) -> bool {
        self.grants.lock().names(shape)
    }

    /// Loads the grants that outlive a work session.
    pub(crate) async fn load_grants(&self) {
        let Ok(context) = self.host() else {
            return;
        };
        let entries = match load(context.as_ref()).await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(%error, "the saved approval grants could not be listed");
                return;
            }
        };
        let mut grants = self.grants.lock();
        for (kind, value) in entries {
            grants.insert("", kind, &value, true);
        }
    }

    /// Drops one lasting grant from memory and from storage.
    ///
    /// A grant that was never there is reported as missing rather than as
    /// removed, so the settings screen never shows a removal that did nothing.
    pub(crate) async fn remove_grant(&self, id: &str) -> anyhow::Result<Value> {
        let Some((kind, value)) = id.split_once('/') else {
            return Err(anyhow::Error::new(ActionError::invalid_input(format!(
                "`{id}` is not a grant id"
            ))));
        };
        let Some(kind) = GrantKind::parse(kind) else {
            return Err(anyhow::Error::new(ActionError::invalid_input(format!(
                "`{id}` names no grant this plugin keeps"
            ))));
        };
        let _writing = self.grant_writes.lock().await;
        let held = self.grants.lock().remove(kind, value);
        let Ok(context) = self.host() else {
            return Ok(removed(id, held));
        };
        let key = format!("{GRANT_PREFIX}{}/{value}", kind.key());
        let stored = context.storage_get(&key).await.ok().flatten().is_some();
        if !held && !stored {
            return Err(anyhow::Error::new(ActionError::not_found(format!(
                "`{id}` names no grant this plugin keeps"
            ))));
        }
        context.storage_delete(&key).await?;
        Ok(removed(id, true))
    }

    /// The `grants.list` action: the grants that last, as the settings screen
    /// lists them.
    pub(crate) async fn list_grants(&self) -> anyhow::Result<Value> {
        let Ok(context) = self.host() else {
            return Ok(serde_json::json!({ "grants": [] }));
        };
        let mut grants = Vec::new();
        for (kind, value) in load(context.as_ref()).await? {
            let created_at = context
                .storage_get(&format!("{GRANT_PREFIX}{}/{value}", kind.key()))
                .await
                .ok()
                .flatten()
                .and_then(|value| {
                    value
                        .get("created_at")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            grants.push(serde_json::json!({
                "id": format!("{}/{value}", kind.key()),
                "kind": kind.key(),
                "value": value,
                "created_at": created_at,
            }));
        }
        Ok(serde_json::json!({ "grants": grants }))
    }
}

/// The answer one removal gives.
fn removed(id: &str, removed: bool) -> Value {
    serde_json::json!({ "id": id, "removed": removed })
}

/// Writes one lasting grant, so it survives a restart.
async fn save(context: &dyn HostContext, kind: GrantKind, value: &str) -> anyhow::Result<()> {
    let key = format!("{GRANT_PREFIX}{}/{value}", kind.key());
    let stored = serde_json::json!({
        "kind": kind.key(),
        "value": value,
        "created_at": Timestamp::now().to_string(),
    });
    context.storage_set(&key, stored, DataClass::Settings).await
}

/// Reads the lasting grants an earlier run saved.
async fn load(context: &dyn HostContext) -> anyhow::Result<Vec<(GrantKind, String)>> {
    let mut entries = Vec::new();
    for key in context.storage_list(Some(GRANT_PREFIX)).await? {
        let Some(rest) = key.strip_prefix(GRANT_PREFIX) else {
            continue;
        };
        let Some((kind, value)) = rest.split_once('/') else {
            continue;
        };
        if let Some(kind) = GrantKind::parse(kind) {
            entries.push((kind, value.to_owned()));
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_grant_belongs_to_its_own_work_session() {
        let mut grants = Grants::default();
        grants.insert("one", GrantKind::Command, "git", false);
        assert!(grants.covers("one", &shape("shell", "git status")));
        assert!(!grants.covers("two", &shape("shell", "git status")));
    }

    #[test]
    fn the_sessions_past_the_limit_are_forgotten() {
        let mut grants = Grants::default();
        for index in 0..SESSIONS_KEPT {
            grants.insert(&format!("s{index}"), GrantKind::Command, "git", false);
        }
        assert_eq!(grants.sessions.len(), SESSIONS_KEPT);
        assert!(grants.covers("s0", &shape("shell", "git status")));
        grants.insert("new", GrantKind::Command, "git", false);
        assert_eq!(grants.sessions.len(), SESSIONS_KEPT, "the bound holds");
        assert!(
            !grants.sessions.contains_key("s1"),
            "the least recently used one is the one forgotten"
        );
        assert!(
            grants.sessions.contains_key("s0"),
            "the one just used stays"
        );
    }

    #[test]
    fn a_command_grant_never_covers_a_chained_command() {
        let mut grants = Grants::default();
        grants.insert("one", GrantKind::Command, "git", false);
        assert!(grants.covers("one", &shape("shell", "git status")));
        for command in [
            "git status && git push",
            "git status; rm -rf /",
            "git status | tee /etc/passwd",
            "bash -c 'git status'",
        ] {
            assert!(
                !grants.covers("one", &shape("shell", command)),
                "{command} is never covered by a program grant"
            );
        }
    }

    #[test]
    fn only_a_named_grant_names_an_escalated_call() {
        let mut grants = Grants::default();
        grants.insert("one", GrantKind::Command, "git", true);
        assert!(
            !grants.names(&shape("shell", "git push")),
            "a program grant is no name for a send"
        );
        grants.insert("", GrantKind::Command, "git push", true);
        assert!(grants.names(&shape("shell", "git push")));
        assert!(!grants.names(&shape("shell", "git pushx")));
        grants.insert("", GrantKind::Command, "rm -r build", true);
        assert!(grants.names(&shape("shell", "rm -r build")));
        assert!(!grants.names(&shape("shell", "rm -rf /")));
        grants.insert("", GrantKind::Tool, "notes/delete_page", true);
        assert!(grants.names(&shape("mcp_notes__delete_page", "")));
    }

    /// One call of one command, as the grants read it.
    fn shape(tool: &str, command: &str) -> Shape {
        let arguments = if command.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::json!({ "command": command })
        };
        Shape::of(
            &ene_domain::safety::FrozenCall::new(
                ene_domain::safety::CallTarget::Core,
                tool.to_owned(),
                arguments,
                ene_domain::safety::CallScope::DialogueTurn {
                    turn_id: ene_domain::id::TurnId::new_uuid(),
                },
            ),
            None,
            &[],
        )
    }
}
