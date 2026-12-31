//! The audit log: what ran, how it ended and why, without the secrets.
//!
//! One entry is one KV value under `audit/<milliseconds>_<uuid>`, so the keys
//! alone sort and page. The log keeps nothing older than [`MAX_AGE_DAYS`], and it
//! is pruned on the first write of a run and then every [`PRUNE_EVERY`]th, so an
//! ordinary write costs no listing.

use std::sync::LazyLock;

use ene_domain::safety::CallTarget;
use ene_plugin_abi::actions::{
    ActionError, AuditDecision, AuditEntry, AuditListRequest, AuditListResponse, audit_actions,
};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{AfterToolInput, ToolOutcome};
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use regex::Regex;
use serde_json::Value;

use crate::ApprovalPlugin;
use crate::inspect::shape::Shape;

pub(crate) const AUDIT_PREFIX: &str = "audit/";

pub(crate) const MAX_ENTRIES: usize = 10_000;

pub(crate) const KEEP_ENTRIES: usize = MAX_ENTRIES * 95 / 100;

pub(crate) const MAX_AGE_DAYS: i64 = 90;

pub(crate) const PRUNE_EVERY: usize = 64;

const DEFAULT_PAGE: usize = 50;

const MAX_PAGE: usize = 200;

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

pub(crate) async fn after_tool(
    plugin: &ApprovalPlugin,
    input: AfterToolInput,
) -> anyhow::Result<()> {
    let Ok(context) = plugin.host() else {
        return Err(anyhow::anyhow!(
            "the approval plugin has no host to record an audit entry in"
        ));
    };
    let now = Timestamp::now();
    let entry = entry_of(&input, now);
    let key = format!("{AUDIT_PREFIX}{:020}_{}", now.as_millisecond(), entry.id);
    context
        .storage_set(&key, serde_json::to_value(&entry)?, DataClass::Settings)
        .await?;
    if plugin.note_write()
        && let Err(error) = prune(context.as_ref(), now).await
    {
        tracing::warn!(%error, "the audit log could not be pruned");
    }
    Ok(())
}

fn entry_of(input: &AfterToolInput, now: Timestamp) -> AuditEntry {
    let shape = Shape::of(&input.call, input.tool.as_ref(), &[]);
    let reason = input
        .summary
        .as_deref()
        .map(scrub)
        .filter(|text| !text.trim().is_empty());
    AuditEntry {
        id: uuid::Uuid::now_v7().to_string(),
        created_at: now.to_string(),
        tool_name: input.call.tool_name().to_owned(),
        target: target_name(input.call.target()),
        decision: match input.outcome {
            ToolOutcome::Succeeded => AuditDecision::Allowed,
            ToolOutcome::Failed => AuditDecision::Failed,
            // A cancelled call is kept apart from a refused one: nobody said no,
            // the work stopped.
            ToolOutcome::Cancelled => AuditDecision::Cancelled,
            ToolOutcome::Denied => AuditDecision::Denied,
        },
        reason,
        risk: shape.risk(shape.declared_risk(input.tool.as_ref())),
        command: shape.runs_commands,
        duration_ms: Some(input.duration_ms),
        answerer: input.answer.as_ref().map(|answer| answer.answerer),
    }
}

fn target_name(target: &CallTarget) -> String {
    match target {
        CallTarget::Core => "core".to_owned(),
        CallTarget::Plugin { plugin_id } => format!("plugin:{plugin_id}"),
        CallTarget::Node { client_id } => format!("node:{client_id}"),
    }
}

/// Deletes the entries past the retention caps — the oldest go first.
async fn prune(context: &dyn HostContext, now: Timestamp) -> anyhow::Result<()> {
    let keys = audit_keys(context).await?;
    let cutoff = now.as_millisecond().saturating_sub(MAX_AGE_DAYS * DAY_MS);
    let over = keys.len().saturating_sub(KEEP_ENTRIES);
    let doomed: Vec<&String> = keys
        .iter()
        .enumerate()
        .filter(|(at, key)| *at < over || millis_of(key).is_some_and(|millis| millis < cutoff))
        .map(|(_, key)| key)
        .collect();
    for key in doomed {
        if let Err(error) = context.storage_delete(key.as_str()).await {
            tracing::warn!(%error, "an expired audit entry could not be deleted");
        }
    }
    Ok(())
}

async fn audit_keys(context: &dyn HostContext) -> anyhow::Result<Vec<String>> {
    let mut keys: Vec<String> = context
        .storage_list(Some(AUDIT_PREFIX))
        .await?
        .into_iter()
        .filter(|key| key.starts_with(AUDIT_PREFIX))
        .collect();
    keys.sort();
    Ok(keys)
}

fn millis_of(key: &str) -> Option<i64> {
    let rest = key.strip_prefix(AUDIT_PREFIX)?;
    let (millis, _) = rest.split_once('_')?;
    millis.parse().ok()
}

pub(crate) async fn invoke_action(
    plugin: &ApprovalPlugin,
    action: &str,
    params: Value,
) -> anyhow::Result<Value> {
    match action {
        audit_actions::LIST => list(plugin, params).await,
        crate::policy::grants::LIST_ACTION => plugin.list_grants().await,
        crate::policy::grants::DELETE_ACTION => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            plugin.remove_grant(&id).await
        }
        other => Err(anyhow::Error::new(ActionError::not_found(format!(
            "the approval plugin has no action `{other}`"
        )))),
    }
}

async fn list(plugin: &ApprovalPlugin, params: Value) -> anyhow::Result<Value> {
    let Ok(context) = plugin.host() else {
        return Err(anyhow::Error::new(ActionError::not_found(
            "the approval plugin has no host to read the audit log from",
        )));
    };
    let request: AuditListRequest = serde_json::from_value(params).map_err(|error| {
        anyhow::Error::new(ActionError::invalid_input(format!(
            "the audit.list request is not usable: {error}"
        )))
    })?;
    let mut keys = audit_keys(context.as_ref()).await?;
    // Newest first, so the first page is what just happened.
    keys.reverse();
    if let Some(cursor) = request.cursor.as_deref() {
        keys.retain(|key| key.as_str() < cursor);
    }
    if let Some(since) = request.since.as_deref() {
        let since = since.parse::<Timestamp>().map_err(|_| {
            anyhow::Error::new(ActionError::invalid(
                "since",
                format!("`{since}` is not an RFC 3339 instant"),
            ))
        })?;
        let since = since.as_millisecond();
        keys.retain(|key| millis_of(key).is_some_and(|millis| millis >= since));
    }
    let take = page_size(request.limit).min(keys.len());
    let mut entries = Vec::with_capacity(take);
    for key in keys.iter().take(take) {
        if let Some(entry) = read_entry(context.as_ref(), key).await {
            entries.push(entry);
        }
    }
    let next_cursor = (keys.len() > take && take > 0)
        .then(|| keys.get(take - 1).cloned())
        .flatten();
    Ok(serde_json::to_value(AuditListResponse {
        entries,
        next_cursor,
    })?)
}

fn page_size(limit: Option<u32>) -> usize {
    match limit {
        Some(0) | None => DEFAULT_PAGE,
        Some(limit) => usize::try_from(limit).map_or(MAX_PAGE, |limit| limit.min(MAX_PAGE)),
    }
}

async fn read_entry(context: &dyn HostContext, key: &str) -> Option<AuditEntry> {
    match context.storage_get(key).await {
        Ok(Some(value)) => match serde_json::from_value::<AuditEntry>(value) {
            Ok(entry) => Some(entry),
            Err(error) => {
                tracing::warn!(%error, key, "an audit entry could not be read");
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, key, "an audit entry could not be read");
            None
        }
    }
}

pub(crate) const REDACTED: &str = "[redacted]";

const SECRET_KEYS: [&str; 4] = ["api_key", "password", "token", "secret"];

/// Whether an argument of this name holds a secret, whatever its value looks like.
pub(crate) fn names_a_secret(key: &str) -> bool {
    SECRET_KEYS
        .iter()
        .any(|secret| key.eq_ignore_ascii_case(secret))
}

const TOKEN: &str = r#"[^\s"',;)\]}&\[{]+"#;

const SECRET: &str = r"[A-Za-z0-9\-_./+=]";

static SCRUB_RULES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let mut sources = vec![
        format!(r"(?i)(bearer\s+)({TOKEN})"),
        format!(r"(?i)(api_key=)({TOKEN})"),
        format!(r"(?i)(password=)({TOKEN})"),
        format!(r"(?i)(token=)({TOKEN})"),
        format!(r"(?i)(secret=)({TOKEN})"),
    ];
    for (marker, least) in [
        ("sk_live_", 8),
        ("sk-", 8),
        ("AKIA", 12),
        ("ghp_", 10),
        ("gho_", 10),
        ("github_pat_", 10),
        ("xoxb-", 10),
        ("AIza", 16),
    ] {
        sources.push(format!(r"(?i)({marker})({SECRET}{{{least},}})"));
    }
    for key in SECRET_KEYS {
        sources.push(format!(r#"(?i)("{key}"\s*:\s*")([^"]+)(")"#));
    }
    sources
        .iter()
        .filter_map(|source| match Regex::new(source) {
            Ok(rule) => Some(rule),
            Err(error) => {
                tracing::warn!(%error, source, "an audit scrub rule is unusable");
                None
            }
        })
        .collect()
});

pub(crate) fn scrub(text: &str) -> String {
    SCRUB_RULES.iter().fold(text.to_owned(), |text, rule| {
        rule.replace_all(&text, "$1[redacted]$3").into_owned()
    })
}
