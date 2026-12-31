//! The scopes a person allowed: for the work at hand, or until they take them back.

use std::collections::{BTreeMap, BTreeSet};

use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use serde_json::Value;

use crate::ApprovalPlugin;
use crate::inspect::shape::{Shape, path_under};
use crate::inspect::shell::program_name;

pub(crate) const GRANT_PREFIX: &str = "grants/";

pub(crate) const LIST_ACTION: &str = "grants.list";

pub(crate) const DELETE_ACTION: &str = "grants.delete";

const SESSIONS_KEPT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GrantKind {
    Dir,
    Command,
    App,
    Server,
    Tool,
}

impl GrantKind {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::Command => "command",
            Self::App => "app",
            Self::Server => "server",
            Self::Tool => "tool",
        }
    }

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewGrant {
    pub(crate) session: String,
    pub(crate) kind: GrantKind,
    pub(crate) value: String,
    pub(crate) permanent: bool,
}

type Scopes = BTreeSet<(GrantKind, String)>;

/// Whether one allowed scope covers this ordinary call.
///
/// A command program never covers a chained or hidden command line: `git`
/// allows `git status` and `git commit`, never `git status && git push`. A
/// folder is only ever a place for files, so it covers a file operation and
/// nothing else: `make install` in a granted folder is still a command nobody
/// allowed.
fn covers(scopes: &Scopes, shape: &Shape) -> bool {
    // Each path may lie in a different granted folder.
    let in_folders = shape.file_operation()
        && !shape.paths.is_empty()
        && shape.paths.iter().all(|path| {
            scopes
                .iter()
                .any(|(kind, folder)| *kind == GrantKind::Dir && path_under(path, folder))
        });
    in_folders
        || scopes.iter().any(|(kind, value)| match kind {
            GrantKind::Dir => false,
            GrantKind::Command => {
                !shape.opaque()
                    && !shape.parsed.chained
                    && shape
                        .program()
                        .is_some_and(|program| program_name(value) == program.name)
            }
            GrantKind::App => !shape.app.is_empty() && value.eq_ignore_ascii_case(&shape.app),
            GrantKind::Server => {
                shape.names_its_server() && value.eq_ignore_ascii_case(&shape.server)
            }
            GrantKind::Tool => value.eq_ignore_ascii_case(&shape.operand()),
        })
}

fn names(scopes: &Scopes, shape: &Shape) -> bool {
    scopes.iter().any(|(kind, value)| match kind {
        GrantKind::Tool => value.eq_ignore_ascii_case(&shape.operand()),
        GrantKind::Command => crate::inspect::actions::names(value, &shape.command),
        _ => false,
    })
}

#[derive(Debug, Default)]
pub(crate) struct Grants {
    sessions: BTreeMap<String, (u64, Scopes)>,
    clock: u64,
}

impl Grants {
    fn insert(&mut self, session: &str, kind: GrantKind, value: &str) {
        self.clock += 1;
        let used = self.clock;
        let held = self.sessions.entry(session.to_owned()).or_default();
        held.0 = used;
        held.1.insert((kind, value.trim().to_owned()));
        while self.sessions.len() > SESSIONS_KEPT {
            let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(session, _)| session.clone())
            else {
                break;
            };
            self.sessions.remove(&oldest);
        }
    }

    fn covers(&mut self, session: &str, shape: &Shape) -> bool {
        self.clock += 1;
        let used = self.clock;
        match self.sessions.get_mut(session) {
            Some((last, scopes)) => {
                *last = used;
                covers(scopes, shape)
            }
            None => false,
        }
    }
}

async fn listed(context: &dyn HostContext) -> anyhow::Result<Scopes> {
    let keys = context.storage_list(Some(GRANT_PREFIX)).await?;
    Ok(keys
        .iter()
        .filter_map(|key| {
            let (kind, value) = key.strip_prefix(GRANT_PREFIX)?.split_once('/')?;
            Some((GrantKind::parse(kind)?, value.to_owned()))
        })
        .collect())
}

/// The saved grants a call is judged with: none while they cannot be read, so
/// the call is asked about instead of passing.
async fn stored(context: &dyn HostContext) -> Scopes {
    listed(context).await.unwrap_or_else(|error| {
        tracing::warn!(%error, "the saved approval grants could not be listed");
        Scopes::new()
    })
}

async fn save(context: &dyn HostContext, kind: GrantKind, value: &str) -> anyhow::Result<()> {
    let key = format!("{GRANT_PREFIX}{}/{value}", kind.key());
    let stored = serde_json::json!({
        "kind": kind.key(),
        "value": value,
        "created_at": Timestamp::now().to_string(),
    });
    context.storage_set(&key, stored, DataClass::Settings).await
}

impl ApprovalPlugin {
    pub(crate) async fn record_grant(&self, grant: &NewGrant) {
        if !grant.permanent {
            self.grants
                .lock()
                .insert(&grant.session, grant.kind, &grant.value);
            return;
        }
        let Ok(context) = self.host() else {
            return;
        };
        if let Err(error) = save(context.as_ref(), grant.kind, &grant.value).await {
            tracing::warn!(%error, "an approval grant could not be saved");
        }
    }

    pub(crate) async fn covers_grant(&self, session: &str, shape: &Shape) -> bool {
        if self.grants.lock().covers(session, shape) {
            return true;
        }
        let Ok(context) = self.host() else {
            return false;
        };
        covers(&stored(context.as_ref()).await, shape)
    }

    pub(crate) async fn granted_operation(&self, shape: &Shape) -> bool {
        let Ok(context) = self.host() else {
            return false;
        };
        names(&stored(context.as_ref()).await, shape)
    }

    /// Drops one lasting grant from storage.
    ///
    /// A grant that was never there is reported as missing rather than as
    /// removed, so the settings screen never shows a removal that did nothing.
    pub(crate) async fn remove_grant(&self, id: &str) -> anyhow::Result<Value> {
        let (kind, value) = id.split_once('/').ok_or_else(|| {
            anyhow::Error::new(ActionError::invalid_input(format!(
                "`{id}` is not a grant id"
            )))
        })?;
        let kind = GrantKind::parse(kind).ok_or_else(|| {
            anyhow::Error::new(ActionError::invalid_input(format!(
                "`{id}` names no grant this plugin keeps"
            )))
        })?;
        let missing = || {
            anyhow::Error::new(ActionError::not_found(format!(
                "`{id}` names no grant this plugin keeps"
            )))
        };
        let Ok(context) = self.host() else {
            return Err(missing());
        };
        // By key, never by value: a grant whose value cannot be read still passes
        // calls, so it must still be possible to take it back.
        if !listed(context.as_ref())
            .await?
            .contains(&(kind, value.to_owned()))
        {
            return Err(missing());
        }
        context
            .storage_delete(&format!("{GRANT_PREFIX}{}/{value}", kind.key()))
            .await?;
        Ok(serde_json::json!({ "id": id, "removed": true }))
    }

    pub(crate) async fn list_grants(&self) -> anyhow::Result<Value> {
        let Ok(context) = self.host() else {
            return Ok(serde_json::json!({ "grants": [] }));
        };
        let mut grants = Vec::new();
        for (kind, value) in listed(context.as_ref()).await? {
            let key = format!("{GRANT_PREFIX}{}/{value}", kind.key());
            let created_at = context
                .storage_get(&key)
                .await
                .ok()
                .flatten()
                .and_then(|stored| {
                    stored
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
