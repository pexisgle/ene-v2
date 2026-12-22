//! Hook commands: each reads one JSON event on standard input and may write
//! one JSON decision on standard output, as Claude Code's hooks do. A hook
//! that fails, times out or answers nothing is ignored.
use super::manifest::HookEvent;
use crate::{actor::Host, approval::Operation, error::denied};
use anyhow::{Context as _, Result};
use ene_core::policy::PermissionIntent;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{path::Path, time::Duration};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const HOOK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER: u64 = 1024 * 1024;

/// Runs every enabled plugin's hooks for `event` in order and collects the
/// decisions, each tagged with its plugin id.
async fn run(
    db: &SqlitePool,
    state: &Path,
    event: HookEvent,
    input: Value,
) -> Vec<(String, Value)> {
    let Ok(plugins) = super::enabled(db, state).await else {
        return Vec::new();
    };
    let mut decisions = Vec::new();
    for plugin in &plugins {
        for command in plugin.manifest.hooks.get(&event).into_iter().flatten() {
            match ask(plugin, command, &input).await {
                Ok(Some(decision)) => decisions.push((plugin.record.id.clone(), decision)),
                Ok(None) => {}
                Err(error) => tracing::warn!(plugin_id = %plugin.record.id, %error, "hook failed"),
            }
        }
    }
    decisions
}

/// Runs one hook command; an empty answer means no decision.
async fn ask(
    plugin: &super::Installed,
    command: &super::manifest::Command,
    input: &Value,
) -> Result<Option<Value>> {
    let text = tokio::time::timeout(HOOK_TIMEOUT, async {
        let (program, args) = command.resolve(&plugin.dir)?;
        let (_child, mut stdin, stdout) =
            crate::process::spawn_with(&program, &args, Some(&plugin.dir), &[])?;
        // A hook may answer without reading its event, so its exit closes the
        // pipe before the event arrives; the answer on stdout still counts.
        if let Err(error) = stdin.write_all(input.to_string().as_bytes()).await
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
        drop(stdin);
        let mut text = String::new();
        stdout.take(MAX_ANSWER).read_to_string(&mut text).await?;
        anyhow::Ok(text)
    })
    .await
    .context("hook timed out")??;
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_str(&text).context("hook answered with invalid JSON")?,
    ))
}

async fn context(host: &Host) -> Option<(SqlitePool, std::path::PathBuf)> {
    host.call(|actor| Box::pin(async { Ok((actor.db.clone(), actor.state.clone())) }))
        .await
        .ok()
}

/// Lets hooks replace the observation or interpretation, for instance to
/// strip personal details. An emptied observation also drops the frame.
pub(crate) async fn mask_perception(
    db: &SqlitePool,
    state: &Path,
    observation: &mut String,
    interpretation: &mut String,
) {
    let input = json!({"event": "perception", "observation": observation, "interpretation": interpretation});
    for (_, decision) in run(db, state, HookEvent::Perception, input).await {
        if let Some(text) = decision["observation"].as_str() {
            text.clone_into(observation);
        }
        if let Some(text) = decision["interpretation"].as_str() {
            text.clone_into(interpretation);
        }
    }
}

/// The speaking rate hooks ask for, if any.
pub(crate) async fn before_speech(db: &SqlitePool, state: &Path, companion: &str) -> Option<f32> {
    let input = json!({"event": "before_speech", "companion_id": companion});
    run(db, state, HookEvent::BeforeSpeech, input)
        .await
        .into_iter()
        .filter_map(|(_, decision)| decision["speed"].as_f64())
        .map(|speed| speed.clamp(0.5, 2.0) as f32)
        .next_back()
}

/// Refuses the call when a hook answers `{"deny": "reason"}`.
///
/// The hook is asked before the rules are read, and it can only refuse: any
/// `allow` or other field it answers is ignored, so a plugin can neither
/// loosen a saved rule nor skip the card a person would have seen.
pub(crate) async fn before_tool(
    host: &Host,
    operation: &Operation,
    intent: &PermissionIntent,
) -> Result<()> {
    let Some((db, state)) = context(host).await else {
        return Ok(());
    };
    let tool = intent.operation();
    let input = json!({
        "event": "before_tool",
        "companion_id": operation.companion,
        "tool": tool,
        "receiver": intent.receiver(),
        "arguments": intent.arguments(),
    });
    for (plugin, decision) in run(&db, &state, HookEvent::BeforeTool, input).await {
        if let Some(reason) = decision["deny"].as_str() {
            tracing::info!(plugin_id = %plugin, tool, reason, "a hook refused the tool call");
            return Err(denied("a plugin hook refused this tool call"));
        }
    }
    Ok(())
}

pub(crate) async fn observe_tool(host: &Host, operation: &Operation, tool: &str, failed: bool) {
    if let Some((db, state)) = context(host).await {
        let input = json!({"event": "after_tool", "companion_id": operation.companion,
            "tool": tool, "is_error": failed});
        run(&db, &state, HookEvent::AfterTool, input).await;
    }
}

/// What hooks want the character to say when it is activated, or when a
/// conversation ends (then `text` is the closing exchange).
pub(crate) async fn character(
    db: &SqlitePool,
    state: &Path,
    companion: &str,
    finished: Option<&str>,
) -> Vec<(String, String)> {
    let (event, input) = match finished {
        Some(text) => (
            HookEvent::ConversationFinished,
            json!({"event": "conversation_finished", "companion_id": companion, "text": text}),
        ),
        None => (
            HookEvent::Activated,
            json!({"event": "activated", "companion_id": companion}),
        ),
    };
    run(db, state, event, input)
        .await
        .into_iter()
        .filter_map(|(plugin, decision)| Some((plugin, decision["say"].as_str()?.to_owned())))
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hooks_read_the_event_and_answer_in_json() -> Result<()> {
        let state = tempfile::tempdir()?;
        // The actor is opened, not started: the test reads the database and
        // the plugin directory directly and never calls into the host.
        crate::keyring::use_session_store();
        let (actor, _jobs) = crate::actor::Actor::open(
            state.path().to_owned(),
            crate::character::bundled::repository(),
        )
        .await?;
        let db = actor.db.clone();
        let dir = state.path().join("plugins/mask");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("plugin.json"),
            r#"{"id":"mask","name":"Mask","hooks":{
                "perception":[["sh","-c","sed 's/.*/{\"observation\":\"[redacted]\"}/'"]],
                "before_speech":[["sh","-c","echo '{\"speed\":9}'"]]}}"#,
        )?;
        super::super::sync(&db, state.path()).await?;
        let (mut observation, mut interpretation) = ("secret".to_owned(), "reading".to_owned());
        mask_perception(&db, state.path(), &mut observation, &mut interpretation).await;
        assert_eq!(observation, "secret", "a disabled plugin runs no hooks");
        sqlx::query(
            "UPDATE records SET body=json_set(body,'$.enabled',json('true')) WHERE kind='plugin'",
        )
        .execute(&db)
        .await?;
        mask_perception(&db, state.path(), &mut observation, &mut interpretation).await;
        assert_eq!(
            (observation.as_str(), interpretation.as_str()),
            ("[redacted]", "reading")
        );
        assert_eq!(before_speech(&db, state.path(), "ene").await, Some(2.0));
        Ok(())
    }
}
