//! The conversation history: listing it, and erasing it everywhere — the rows,
//! the plugins' own conversation files, and the loops that must pause while an
//! erasure runs.

use super::{Kernel, SETTINGS_DIR, admin::plugin_list, companions::refresh_blobs};
use crate::{
    dialogue::compact,
    error::{KernelError, KernelResult},
    resident::Order,
};
use ene_domain::id::{CompanionId, PluginId};
use ene_store::timeline::HistoryPage;
use std::path::Path;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

impl Kernel {
    /// One page of a companion's timeline, or of the person's whole log.
    pub async fn list_history(
        &self,
        companion_id: Option<&CompanionId>,
        before_seq: Option<i64>,
        limit: u32,
    ) -> KernelResult<HistoryPage> {
        Ok(self
            .inner
            .store
            .list_history(companion_id, before_seq, None, limit)
            .await?)
    }

    /// Erases conversation data everywhere, keeping settings and usage.
    pub async fn erase_history(&self, companion_id: Option<&CompanionId>) -> KernelResult<()> {
        // One erasure at a time, so two of them never pause loops in opposite
        // orders and wait on each other.
        let accepting = self.inner.accepting.lock().await;
        let paused = self.pause_loops(companion_id).await;
        let report = self.erase_rows(companion_id).await;
        resume_loops(paused);
        drop(accepting);
        erase_outcome("the history is gone", &report?)
    }

    /// Erases the rows, the plugins' own files and tells the plugins, answering
    /// what could not be finished.
    async fn erase_rows(&self, companion_id: Option<&CompanionId>) -> KernelResult<Vec<String>> {
        // A compaction already running must not write back the history that is
        // about to go.
        self.inner.bump_erase_generation();
        self.inner
            .store
            .erase_conversation_history(companion_id)
            .await?;
        match companion_id {
            Some(companion_id) => refresh_blobs(&self.inner, companion_id).await,
            None => {
                for companion_id in self.companions() {
                    refresh_blobs(&self.inner, &companion_id).await;
                }
            }
        }
        // What each plugin had been handed of this history is gone with it, and
        // so is the prefix it built from it.
        compact::forget_cursors(&self.inner.store, companion_id, None).await;
        self.inner.plugins.forget_companion_prefixes(companion_id);
        let plugins = self
            .inner
            .plugins
            .run_on_history_erased(
                None,
                &ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                    companion_id: companion_id.cloned(),
                },
                &CancellationToken::new(),
            )
            .await;
        // A whole-history erase forgets the plugins' own files too. A single
        // companion's erase leaves them: they carry no companion column, so
        // removing them would erase the other companions' data as well.
        let files = if companion_id.is_none() {
            self.erase_plugin_conversation_files()
        } else {
            Vec::new()
        };
        self.inner
            .with_state(|state| state.history_erased(companion_id));
        let mut left = plugins_left(&plugins);
        left.extend(files_left(&files));
        Ok(left)
    }

    /// Removes the conversation-derived files of every plugin that keeps any,
    /// leaving each plugin's `settings/` where the person's own edits live
    /// ([plugins](docs/design/plugins.md) 4). Every plugin is included, on or
    /// not: one that is off this run still kept files last run.
    fn erase_plugin_conversation_files(&self) -> Vec<String> {
        let mut failures = Vec::new();
        for plugin_id in self.inner.plugins.conversation_data_stores() {
            let Some(directory) = self.inner.store.plugin_data_dir(&plugin_id) else {
                continue;
            };
            failures.extend(erase_conversation_files(&plugin_id, &directory));
        }
        for failure in &failures {
            tracing::warn!(
                failure,
                "a plugin's conversation file could not be erased, so the erase is partial"
            );
        }
        failures
    }

    /// Stops the loops an erasure concerns, and answers the senders that let
    /// them go again.
    pub(super) async fn pause_loops(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Vec<oneshot::Sender<()>> {
        let paused = match companion_id {
            Some(companion_id) => vec![companion_id.clone()],
            None => self.companions(),
        };
        let mut stopped = Vec::new();
        let mut resume = Vec::new();
        for companion_id in paused {
            let (stop_tx, stop_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            if self.send_order(
                &companion_id,
                Order::Pause {
                    stopped: stop_tx,
                    resume: resume_rx,
                },
            ) {
                stopped.push(stop_rx);
                resume.push(resume_tx);
            }
        }
        for stopped in stopped {
            stopped.await.ok();
        }
        resume
    }
}

/// Lets the loops go again after an erasure.
pub(super) fn resume_loops(paused: Vec<oneshot::Sender<()>>) {
    for resume in paused {
        resume.send(()).ok();
    }
}

/// `Ok` when the erasure is complete, else the typed error naming what is gone
/// and what is left.
pub(super) fn erase_outcome(gone: &str, left: &[String]) -> KernelResult<()> {
    if left.is_empty() {
        return Ok(());
    }
    Err(KernelError::partial_erase(format!(
        "{gone}, but {}",
        left.join("; ")
    )))
}

/// The sentence naming the plugins that never confirmed an erasure.
pub(super) fn plugins_left(plugins: &[PluginId]) -> Vec<String> {
    if plugins.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "these plugins did not confirm: {}",
        plugin_list(plugins)
    )]
}

/// The sentence naming the files that could not be removed.
fn files_left(failures: &[String]) -> Vec<String> {
    if failures.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "these files could not be removed: {}",
        failures.join(", ")
    )]
}

/// Removes every child of one plugin's own folder except `settings/`, and
/// answers what could not be removed. One child that cannot be deleted does not
/// stop the rest: what is left is a partial erase, named by plugin and kind of
/// failure and never by the host's own paths.
fn erase_conversation_files(plugin_id: &PluginId, directory: &Path) -> Vec<String> {
    let mut failures = Vec::new();
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return failures,
        Err(error) => {
            tracing::warn!(
                plugin = %plugin_id,
                path = %directory.display(),
                %error,
                "a plugin's data folder could not be read, so its conversation files stay"
            );
            failures.push(format!("{plugin_id}: {}", error.kind()));
            return failures;
        }
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(SETTINGS_DIR))
        {
            continue;
        }
        let path = entry.path();
        let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let removed = if is_directory {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed {
            tracing::warn!(
                plugin = %plugin_id,
                path = %path.display(),
                %error,
                "a plugin's conversation file could not be erased"
            );
            failures.push(format!("{plugin_id}: {}", error.kind()));
        }
    }
    failures
}
