//! The audit log: what ran, how it ended and why, without the secrets.
//!
//! Every tool run reaches `after_tool`, including the head's own pinned
//! tools, and every refusal and cancellation too, so the log shows the
//! decisions and not only the calls that went through
//! ([work](docs/design/work.md) 3-2). `audit.list` reads it back newest
//! first for the settings screen (`audit.v1`,
//! [plugins](docs/design/plugins.md) 3-6).
//!
//! Three rules keep the log usable:
//!
//! - One entry is one KV value under `audit/<milliseconds>_<uuid>`, so the
//!   keys alone sort and page, and the time-ordered UUID keeps two entries of
//!   the same millisecond in the order they were written.
//! - Secret-looking tokens are scrubbed before anything is saved
//!   ([plugins](docs/design/plugins.md) 4): a bearer token, `sk-...`, and the
//!   value of `api_key=`, `password=`, `token=` or `secret=`.
//! - The log keeps at most [`MAX_ENTRIES`] entries and no entry older than
//!   [`MAX_AGE_DAYS`] days. The oldest go first, and a full log is emptied down
//!   to [`KEEP_ENTRIES`] in one pass, so an ordinary write costs no listing.

use ene_domain::safety::CallTarget;
use ene_domain::types::{Risk, ToolDef};
use ene_plugin_abi::actions::{
    ActionError, AuditDecision, AuditEntry, AuditListRequest, AuditListResponse, audit_actions,
};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{AfterToolInput, ToolOutcome};
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use serde_json::Value;

use crate::ApprovalPlugin;
use crate::shape::Shape;

/// The KV prefix every audit entry sits under.
pub(crate) const AUDIT_PREFIX: &str = "audit/";

/// The most entries the log keeps.
pub(crate) const MAX_ENTRIES: usize = 10_000;

/// How many entries a prune keeps, leaving room for the writes that follow
/// before the cap is reached again: a full log is emptied down to this in one
/// pass, and the writes after it are counted instead of listed.
pub(crate) const KEEP_ENTRIES: usize = MAX_ENTRIES * 95 / 100;

/// How long an entry stays before it is pruned.
pub(crate) const MAX_AGE_DAYS: i64 = 90;

/// What one `audit.list` page holds when the request names no limit.
const DEFAULT_PAGE: usize = 50;

/// The most one `audit.list` page holds.
const MAX_PAGE: usize = 200;

/// What a scrubbed secret is replaced with.
const REDACTED: &str = "[redacted]";

/// The millisecond of one day, for the retention cutoff.
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// How many writes pass between the age-based prunes of the log. The count
/// cap is enforced on every write that crosses it, so a full log never grows;
/// the age cap is swept this often, which keeps an ordinary write free of a
/// storage listing.
pub(crate) const PRUNE_EVERY: usize = 64;

/// The `after_tool` hook: one entry for the run, then the retention caps.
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
    retain(plugin, context.as_ref(), now).await;
    Ok(())
}

/// Applies the retention caps, counting from memory so an ordinary write
/// costs no storage listing: the log is listed when this plugin has not
/// counted it yet, when the write takes it past the count cap, and every
/// [`PRUNE_EVERY`] writes for the age cap.
async fn retain(plugin: &ApprovalPlugin, context: &dyn HostContext, now: Timestamp) {
    let state = plugin.audit();
    let (writes, held) = state.note_write();
    let must_prune = held.is_none()
        || writes.is_multiple_of(PRUNE_EVERY)
        || held.is_some_and(|entries| entries > MAX_ENTRIES);
    if !must_prune {
        return;
    }
    match prune(context, now).await {
        Some(remaining) => state.set_entries(remaining),
        None => state.forget(),
    }
}

/// One audited run, with its summary scrubbed of secrets.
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
        target: target_of(input.call.target()),
        decision: decision_of(input.outcome),
        reason,
        risk: risk_of(&shape, input.tool.as_ref()),
        command: shape.runs_commands,
        duration_ms: Some(input.duration_ms),
        answerer: input.answer.as_ref().map(|answer| answer.answerer),
    }
}

/// How one run ended, as the log names it.
fn decision_of(outcome: ToolOutcome) -> AuditDecision {
    match outcome {
        ToolOutcome::Succeeded => AuditDecision::Allowed,
        ToolOutcome::Failed => AuditDecision::Failed,
        // A cancelled call is kept apart from a refused one: nobody said no,
        // the work stopped.
        ToolOutcome::Cancelled => AuditDecision::Cancelled,
        ToolOutcome::Denied => AuditDecision::Denied,
    }
}

/// The risk the call carried: what its tool declared, raised by what its
/// arguments do.
fn risk_of(shape: &Shape, tool: Option<&ToolDef>) -> Risk {
    shape.risk(shape.declared_risk(tool))
}

/// What the call targeted, as the log names it.
fn target_of(target: &CallTarget) -> String {
    crate::target_name(target)
}

/// Deletes the entries past the retention caps — the oldest go first — and
/// answers how many remain. `None` means the log could not be read, so the
/// count is forgotten and the next write lists it again.
async fn prune(context: &dyn HostContext, now: Timestamp) -> Option<usize> {
    let keys = match audit_keys(context).await {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, "the audit log could not be pruned");
            return None;
        }
    };
    let cutoff = now.as_millisecond().saturating_sub(MAX_AGE_DAYS * DAY_MS);
    let mut doomed: Vec<&String> = keys
        .iter()
        .filter(|key| millis_of(key).is_some_and(|millis| millis < cutoff))
        .collect();
    let over = keys.len().saturating_sub(KEEP_ENTRIES);
    if over > 0 {
        doomed.extend(keys.iter().take(over));
    }
    if doomed.is_empty() {
        return Some(keys.len());
    }
    doomed.sort();
    doomed.dedup();
    for key in &doomed {
        if let Err(error) = context.storage_delete(key.as_str()).await {
            tracing::warn!(%error, "an expired audit entry could not be deleted");
        }
    }
    Some(keys.len().saturating_sub(doomed.len()))
}

/// Every audit key, oldest first.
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

/// The millisecond an audit key was written at, when the key carries one.
fn millis_of(key: &str) -> Option<i64> {
    let rest = key.strip_prefix(AUDIT_PREFIX)?;
    let (millis, _) = rest.split_once('_')?;
    millis.parse().ok()
}

/// One action of `POST /v1/plugins/{id}/action`.
pub(crate) async fn invoke_action(
    plugin: &ApprovalPlugin,
    action: &str,
    params: Value,
) -> anyhow::Result<Value> {
    match action {
        audit_actions::LIST => list(plugin, params).await,
        crate::grants::LIST_ACTION => plugin.list_grants().await,
        crate::grants::DELETE_ACTION => {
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

/// The `audit.list` action: the newest entries first, paged and filterable.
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
    let mut next_cursor = None;
    if keys.len() > take && take > 0 {
        next_cursor = keys.get(take - 1).cloned();
    }
    let response = AuditListResponse {
        entries,
        next_cursor,
    };
    Ok(serde_json::to_value(response)?)
}

/// How many entries one page holds: 50 unless the request asks for fewer,
/// and never more than [`MAX_PAGE`].
fn page_size(limit: Option<u32>) -> usize {
    match limit {
        Some(0) | None => DEFAULT_PAGE,
        Some(limit) => usize::try_from(limit).map_or(MAX_PAGE, |limit| limit.min(MAX_PAGE)),
    }
}

/// One stored entry, or nothing when the value no longer parses.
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

/// Removes secret-looking values, so the log never keeps a credential: a
/// bearer token, the key families providers issue (`sk-`, `AKIA`, `ghp_`,
/// `github_pat_`, `xoxb-`, `AIza`, `sk_live_`, …), the value of `api_key=`,
/// `password=`, `token=` or `secret=`, and the value of a JSON member whose
/// key names one of them.
pub(crate) fn scrub(text: &str) -> String {
    let text = redact_after(text, "bearer ", 1, token_run);
    let text = redact_after(&text, "sk_live_", 8, secret_run);
    let text = redact_after(&text, "sk-", 8, secret_run);
    let text = redact_after(&text, "AKIA", 12, secret_run);
    let text = redact_after(&text, "ghp_", 10, secret_run);
    let text = redact_after(&text, "gho_", 10, secret_run);
    let text = redact_after(&text, "github_pat_", 10, secret_run);
    let text = redact_after(&text, "xoxb-", 10, secret_run);
    let text = redact_after(&text, "AIza", 16, secret_run);
    let text = redact_after(&text, "api_key=", 1, token_run);
    let text = redact_after(&text, "password=", 1, token_run);
    let text = redact_after(&text, "token=", 1, token_run);
    let text = redact_after(&text, "secret=", 1, token_run);
    scrub_json(&text)
}

/// Removes the value of every JSON member whose key names a secret, so
/// `{"api_key": "abc123"}` never keeps the key.
fn scrub_json(text: &str) -> String {
    let text = redact_json_member(text, "api_key");
    let text = redact_json_member(&text, "password");
    let text = redact_json_member(&text, "token");
    redact_json_member(&text, "secret")
}

/// Replaces the value of one `"key"` JSON member with [`REDACTED`], keeping
/// the key so the log still says what was there.
fn redact_json_member(text: &str, key: &str) -> String {
    let marker = format!("\"{key}\"");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find_ascii_ci(rest, &marker) {
        let after = at + marker.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        match json_value_span(tail) {
            Some((start, length)) if length > 0 => {
                out.push_str(&tail[..start]);
                out.push_str(REDACTED);
                rest = &tail[start + length..];
            }
            _ => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// Where a JSON member's quoted value starts and how long it is, read from
/// right after its key: spaces, `:`, spaces, `"`, the value, `"`.
fn json_value_span(tail: &str) -> Option<(usize, usize)> {
    let colon = tail.find(':').filter(|at| *at <= 32)?;
    let after_colon = &tail[colon + 1..];
    let spaces = after_colon.len() - after_colon.trim_start_matches(' ').len();
    if !after_colon[spaces..].starts_with('"') {
        return None;
    }
    let start = colon + 1 + spaces + 1;
    let length = tail.get(start..)?.find('"')?;
    Some((start, length))
}

/// Replaces every value that follows `marker` with [`REDACTED`], leaving the
/// rest of the text as it was. A value shorter than `min_len` is not a secret
/// and stays.
fn redact_after(text: &str, marker: &str, min_len: usize, run: fn(&str) -> usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find_ascii_ci(rest, marker) {
        let value_start = at + marker.len();
        let tail = &rest[value_start..];
        let length = run(tail);
        out.push_str(&rest[..value_start]);
        if length >= min_len {
            out.push_str(REDACTED);
            rest = &tail[length..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// The first index of `needle` in `haystack`, ignoring ASCII case.
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|start| haystack[*start..*start + needle.len()].eq_ignore_ascii_case(needle))
}

/// How far a `key=value` value runs: to whitespace, a quote or a separator.
fn token_run(text: &str) -> usize {
    text.char_indices()
        .find(|(_, character)| {
            character.is_whitespace()
                || matches!(
                    character,
                    '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '&' | '[' | '{'
                )
        })
        .map_or(text.len(), |(at, _)| at)
}

/// How far the body of a token secret runs: letters, digits, `-`, `_`, `.`,
/// `/`, `+` and `=`, so one key is redacted whole however it was written.
fn secret_run(text: &str) -> usize {
    text.char_indices()
        .find(|(_, character)| {
            !(character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | '.' | '/' | '+' | '='))
        })
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_token_is_scrubbed() {
        let text = scrub("curl -H 'Authorization: Bearer abc123def456' https://example.com");
        assert!(!text.contains("abc123def456"), "{text}");
        assert!(text.contains("Bearer [redacted]"), "{text}");
        assert!(text.contains("https://example.com"), "the rest stays");
    }

    #[test]
    fn a_key_value_secret_is_scrubbed() {
        let text =
            scrub("POST /v1?api_key=sk-live-9abcdef123&token=tok-42 password=hunter2 secret=x");
        assert!(!text.contains("sk-live-9abcdef123"), "{text}");
        assert!(!text.contains("tok-42"), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("api_key=[redacted]"), "{text}");
        assert!(text.contains("token=[redacted]"), "{text}");
    }

    #[test]
    fn a_short_value_is_not_treated_as_a_secret() {
        assert_eq!(scrub("token="), "token=");
        assert_eq!(scrub("sk-abc"), "sk-abc", "too short to be a key");
        assert_eq!(scrub("Bearer"), "Bearer");
        assert_eq!(
            scrub("sk-abc123456789"),
            "sk-[redacted]",
            "a key of a realistic length goes"
        );
    }

    #[test]
    fn scrubbing_leaves_ordinary_text_alone() {
        let text = "wrote 3 files in /home/u/ene; exit 0";
        assert_eq!(scrub(text), text);
        assert_eq!(scrub("認証は通った"), "認証は通った");
    }

    #[test]
    fn a_key_is_redacted_whole_however_it_was_written() {
        assert_eq!(
            scrub("token sk-proj-a.b/c+d=e, then done"),
            "token sk-[redacted], then done",
            "one key, one redaction, even with a path and a separator in it"
        );
    }

    #[test]
    fn every_provider_key_family_is_redacted() {
        for (text, expected) in [
            ("AKIAIOSFODNN7EXAMPLE", "AKIA[redacted]"),
            ("ghp_abcdefghij", "ghp_[redacted]"),
            ("gho_abcdefghij", "gho_[redacted]"),
            ("github_pat_abcdefghij", "github_pat_[redacted]"),
            ("xoxb-abcdefghij", "xoxb-[redacted]"),
            ("AIzaSyA1234567890abcdef", "AIza[redacted]"),
            ("sk_live_abcdefgh", "sk_live_[redacted]"),
        ] {
            assert_eq!(scrub(text), expected, "{text}");
        }
    }

    #[test]
    fn a_short_key_is_left_alone() {
        for text in ["AKIA12345", "ghp_abcd", "xoxb-abc", "AIzaabc"] {
            assert_eq!(scrub(text), text, "{text} is too short to be a key");
        }
    }

    #[test]
    fn a_json_member_that_names_a_secret_loses_its_value() {
        let text =
            r#"{"api_key": "abc123", "password" : "hunter2", "token":"toksecret", "secret":""}"#;
        let scrubbed = scrub(text);
        assert!(!scrubbed.contains("abc123"), "{scrubbed}");
        assert!(!scrubbed.contains("hunter2"), "{scrubbed}");
        assert!(!scrubbed.contains("toksecret"), "{scrubbed}");
        assert!(
            scrubbed.contains(r#""api_key": "[redacted]""#),
            "{scrubbed}"
        );
        assert!(
            scrubbed.contains(r#""password" : "[redacted]""#),
            "{scrubbed}"
        );
        assert!(scrubbed.contains(r#""token":"[redacted]""#), "{scrubbed}");
        assert!(
            scrubbed.contains(r#""secret":"""#),
            "an empty value carries nothing: {scrubbed}"
        );
        assert_eq!(
            scrub(r#"{"path": "/home/u/ene/a.txt"}"#),
            r#"{"path": "/home/u/ene/a.txt"}"#,
            "an ordinary member stays"
        );
    }

    #[test]
    fn a_page_is_fifty_by_default_and_two_hundred_at_most() {
        assert_eq!(page_size(None), 50);
        assert_eq!(page_size(Some(0)), 50);
        assert_eq!(page_size(Some(7)), 7);
        assert_eq!(page_size(Some(5_000)), 200);
    }

    #[test]
    fn the_millisecond_of_a_key_is_read_back() {
        let key = "audit/000000001700000000000_0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        assert_eq!(millis_of(key), Some(1_700_000_000_000));
        assert_eq!(millis_of("grants/dir/a"), None);
        assert_eq!(millis_of("audit/nonsense"), None);
    }
}
