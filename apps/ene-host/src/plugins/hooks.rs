//! Hook commands: each reads one JSON event on standard input and may write
//! one JSON decision on standard output, as Claude Code's hooks do. A hook
//! that fails, times out or answers nothing is ignored.

use super::{Installed, Plugins, manifest::HookEvent};
use crate::{approval::Operation, device::perception::Seen, error::denied};
use anyhow::{Context as _, Result};
use ene_core::policy::PermissionIntent;
use ene_sidecar::process;
use serde_json::{Value, json};
use std::time::Duration;

const HOOK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 1024 * 1024;

/// Runs one hook command; an empty answer means no decision.
async fn ask(
    plugin: &Installed,
    command: &super::manifest::Command,
    input: &Value,
) -> Result<Option<Value>> {
    let (program, args) = command.resolve(&plugin.dir)?;
    let mut command = process::prepare(program, Some(&plugin.dir));
    command.args(args);
    let input = input.to_string();
    let answer = process::output(command, input.as_bytes(), MAX_ANSWER, HOOK_TIMEOUT);
    let text = answer.await?.stdout_text();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_str(&text).context("hook answered with invalid JSON")?,
    ))
}

impl Plugins {
    /// Runs every enabled plugin's hooks for `event` in order, in the order the
    /// plugins are listed, with the plugin that answered each decision.
    async fn run(&self, event: HookEvent, input: Value) -> Vec<(String, Value)> {
        let _run = self.0.hooks.read().await;
        let Ok(plugins) = self.enabled().await else {
            return Vec::new();
        };
        let mut decisions = Vec::new();
        for plugin in &plugins {
            for command in plugin.manifest.hooks.get(&event).into_iter().flatten() {
                match ask(plugin, command, &input).await {
                    Ok(Some(decision)) => decisions.push((plugin.id().to_owned(), decision)),
                    Ok(None) => {}
                    Err(error) => tracing::warn!(plugin_id = %plugin.id(), %error, "hook failed"),
                }
            }
        }
        decisions
    }

    /// Lets hooks replace the observation or interpretation, for instance to
    /// strip personal details. An emptied observation drops the whole report.
    pub(crate) async fn mask_perception(&self, seen: &mut Seen) {
        let input = json!({
            "event": "perception",
            "observation": seen.observation,
            "interpretation": seen.interpretation,
        });
        for (_, decision) in self.run(HookEvent::Perception, input).await {
            if let Some(text) = decision["observation"].as_str() {
                text.clone_into(&mut seen.observation);
            }
            if let Some(text) = decision["interpretation"].as_str() {
                text.clone_into(&mut seen.interpretation);
            }
        }
    }

    /// The speaking rate hooks ask for, if any.
    pub(crate) async fn before_speech(&self, companion: &str) -> Option<f32> {
        let input = json!({"event": "before_speech", "companion_id": companion});
        self.run(HookEvent::BeforeSpeech, input)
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
        &self,
        operation: &Operation,
        intent: &PermissionIntent,
    ) -> Result<()> {
        let tool = intent.operation();
        let input = json!({
            "event": "before_tool",
            "companion_id": operation.companion,
            "tool": tool,
            "receiver": intent.receiver(),
            "arguments": intent.arguments(),
        });
        for (plugin, decision) in self.run(HookEvent::BeforeTool, input).await {
            if let Some(reason) = decision["deny"].as_str() {
                tracing::info!(plugin_id = %plugin, tool, reason, "a hook refused the tool call");
                return Err(denied("a plugin hook refused this tool call"));
            }
        }
        Ok(())
    }

    pub(crate) async fn observe_tool(&self, operation: &Operation, tool: &str, failed: bool) {
        let input = json!({
            "event": "after_tool",
            "companion_id": operation.companion,
            "tool": tool,
            "is_error": failed,
        });
        self.run(HookEvent::AfterTool, input).await;
    }

    /// What hooks have a companion say, if anything: about the words that
    /// `finished` a conversation, or without them as it arrives on a device.
    pub(crate) async fn remark(&self, companion: &str, finished: Option<&str>) -> Option<String> {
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
        self.run(event, input)
            .await
            .into_iter()
            .filter_map(|(_, decision)| Some(decision["say"].as_str()?.to_owned()))
            .next_back()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::testing::{TestActor, child};
    use anyhow::bail;
    use std::path::Path;

    /// The command of a hook in `dir` that says `answer` when it is told `word`.
    fn answers(dir: &Path, word: &str, answer: &Value) -> Result<Vec<String>> {
        #[cfg(windows)]
        let (shell, script) = (
            vec!["cmd", "/c"],
            format!("@findstr {word} >nul && echo {answer}"),
        );
        #[cfg(unix)]
        let (shell, script) = (vec!["sh"], format!("grep -q {word} && echo '{answer}'"));
        let name = format!("{word}.cmd");
        std::fs::write(dir.join(&name), script)?;
        let words = shell.into_iter().chain([name.as_str()]);
        Ok(words.map(str::to_owned).collect())
    }

    /// A hook that takes its time, and writes how far it is to the file it is told.
    #[tokio::test]
    #[ignore = "the hook of another test"]
    async fn slow() -> Result<()> {
        let Some(told) = child::told() else {
            return Ok(());
        };
        let [progress] = &told[..] else {
            bail!("a file");
        };
        std::fs::write(progress, "runs")?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::write(progress, "ended")?;
        Ok(())
    }

    #[tokio::test]
    async fn hooks_read_the_event_and_answer_in_json() -> Result<()> {
        let actor = TestActor::new().await?;
        let plugins = &actor.host.plugins;
        let dir = actor.state.join("plugins/mask");
        std::fs::create_dir_all(&dir)?;
        let manifest = json!({"id": "mask", "name": "Mask", "hooks": {
            "perception": [answers(&dir, "secret", &json!({"observation": "[redacted]"}))?],
            "before_speech": [answers(&dir, "ene", &json!({"speed": 9}))?],
        }});
        std::fs::write(dir.join("plugin.json"), manifest.to_string())?;
        let mut seen = Seen {
            observation: "secret".into(),
            interpretation: "reading".into(),
        };
        plugins.mask_perception(&mut seen).await;
        assert_eq!(
            seen.observation, "secret",
            "a disabled plugin runs no hooks"
        );
        plugins.keep_enabled("mask").await?;
        plugins.mask_perception(&mut seen).await;
        assert_eq!(seen.observation, "[redacted]");
        assert_eq!(seen.interpretation, "reading");
        assert_eq!(plugins.before_speech("ene").await, Some(2.0));
        Ok(())
    }
}
