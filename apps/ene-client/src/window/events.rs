use super::*;

pub(super) fn apply_update(
    this: &mut Window,
    update: Update,
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    match update {
        Update::WatchAvailable(available) => this.watch_available = available,
        Update::Connection(value) => connection(this, value, window, cx),
        Update::Event(event) => apply_event(this, event),
        Update::History(id, before, page) => this.conversations.history(id, before, page),
        Update::Settings(settings) => {
            this.settings.replace_data(settings);
            // The reload landed, so the stale revision the offer retried is gone.
            this.settings_conflict = false;
            this.sync_setup(window, cx);
        }
        Update::Providers(catalog) => {
            this.settings.presets = catalog.presets;
            this.sync_setup(window, cx);
        }
        Update::ClientPlugins(preferences, rows) => {
            this.local.desktop_plugins = preferences;
            this.local.plugin_rows = rows;
            this.persist();
        }
        Update::Workspace(path) => {
            this.local.workspace = Some(path);
            this.persist();
            this.notice = "作業フォルダーを変更しました。".into();
        }
        Update::AvatarScale(scale) => {
            this.local.avatar_scale = scale;
            this.persist();
        }
        Update::Voice(diagnostics) => this.voice = diagnostics,
        Update::Transcription {
            text,
            is_final,
            diagnostic,
        } => {
            transcription(this, text, is_final, diagnostic);
        }
        Update::Models {
            connection,
            role,
            revision,
            ids,
        } => {
            this.settings
                .receive_models(connection, revision, role, ids);
        }
        Update::ConnectionWrite { key, saved_id } => {
            this.settings.finish_connection_write(&key, saved_id)
        }
        Update::McpTools(connection, tools) => {
            if this
                .settings
                .editing(crate::settings::Form::Provider, &connection)
            {
                this.notice = format!("公開可能な MCP ツールを {} 件取得しました。", tools.len());
                this.settings.mcp_tools = tools;
            }
        }
        Update::PreviewReply(id, result) => {
            if this.settings.preview_pending != Some(id) {
                return;
            }
            this.settings.preview_pending = None;
            match result {
                Ok(text) => this.settings.preview_reply = text,
                Err(error) => {
                    this.notice = error
                        .message
                        .unwrap_or_else(|| "応答プレビューに失敗しました。".into())
                }
            }
        }
        Update::Audit(audit) => this.settings.audit = audit,
        Update::RemoteHost(endpoint) => {
            this.settings.remote_current = endpoint;
            this.notice = "既定のホスト接続先を保存しました。".into();
        }
        Update::BargeIn => this.playback.interrupt(),
        Update::Audio(audio) => {
            if !play(this, &audio, cx) {
                return;
            }
        }
        Update::Notice(text) => this.notice = text,
        Update::SettingsConflict(text) => {
            this.settings_conflict = true;
            this.notice = text;
        }
        Update::SendResult { key, error } => {
            if let Some(draft) = &mut this.draft
                && draft.request.mutation.request_key == key
            {
                if let Some(error) = error {
                    draft.sending = false;
                    this.notice = error;
                } else {
                    if this.companion == draft.request.companion_id
                        && this.input.read(cx).value().trim() == draft.input
                    {
                        this.input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                    }
                    if let Some(files) = this.attachments.get_mut(&draft.request.companion_id) {
                        files.retain(|file| !draft.files.contains(file));
                    }
                    this.draft = None;
                }
            }
        }
        Update::SetupFinished => this.onboarding.idle(),
        Update::SetupFailed(text) => {
            this.onboarding.idle();
            this.notice = text;
        }
    }
    cx.notify();
}

/// Plays one audio packet, reporting whether the pod's state changed.
fn play(this: &mut Window, audio: &w::AudioOutput, cx: &mut Context<Window>) -> bool {
    if !this.local.speaker {
        return false;
    }
    let speaking = !this.playback.utterance.is_empty();
    match this.playback.push(audio) {
        Err(_) => this.notice = "音声出力を開けません。".into(),
        Ok(()) if audio.end => settle_playback(cx),
        Ok(()) => return !speaking,
    }
    true
}

/// Polls until the last utterance has played, then drops its speaking state;
/// the output callback cannot redraw the pod itself.
fn settle_playback(cx: &mut Context<Window>) {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(200))
                .await;
            let Ok(done) = this.update(cx, |this, cx| {
                if this.playback.utterance.is_empty() {
                    return true;
                }
                let settled = this.playback.settle();
                if settled {
                    cx.notify();
                }
                settled
            }) else {
                return;
            };
            if done {
                return;
            }
        }
    })
    .detach();
}

fn transcription(this: &mut Window, text: String, is_final: bool, diagnostic: bool) {
    if is_final {
        this.voice.interim_text.clear();
        if diagnostic {
            this.settings.voice.transcript.clone_from(&text);
        }
        this.voice.remember(text);
    } else {
        this.voice.interim_text = text;
    }
}

fn connection(
    window: &mut Window,
    connected: bool,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let was_connected = window.connected;
    window.connected = connected;
    window.ever_connected |= connected;
    if connected {
        window.submit(Action::Settings);
        return;
    }
    if was_connected {
        window.onboarding.disconnected(gpui, cx);
        window.settings.disconnect(gpui, cx);
    }
    window.settings.clear_editor_results();
    window.settings.models.clear();
    if let Some(draft) = &mut window.draft {
        draft.sending = false;
    }
    window.playback.clear();
    window.voice.reset();
    window.voice.stt_status = "未接続".into();
    window.conversations.disconnect();
}

fn apply_event(this: &mut Window, event: w::Event) {
    let cursor = event.cursor.into_option().unwrap_or_default();
    if this
        .cursor
        .as_ref()
        .is_some_and(|old| old.epoch == cursor.epoch && old.sequence >= cursor.sequence)
        && !matches!(event.payload, Some(Payload::Snapshot(_)))
    {
        return;
    }
    if this
        .cursor
        .as_ref()
        .is_some_and(|old| old.epoch != cursor.epoch)
    {
        this.conversations = Default::default();
    }
    this.cursor = Some(cursor);
    match event.payload {
        Some(Payload::Snapshot(snapshot)) => {
            this.conversations.restore_snapshot(&snapshot);
            this.snapshot = *snapshot;
            if !this
                .snapshot
                .companions
                .iter()
                .any(|item| item.id == this.companion)
            {
                this.companion = this
                    .snapshot
                    .companions
                    .first()
                    .map_or_else(String::new, |item| item.id.clone());
            }
            if !this.companion.is_empty() {
                this.submit(Action::History(this.companion.clone(), 0));
            }
        }
        Some(payload @ (Payload::Message(_) | Payload::Turn(_) | Payload::Delta(_))) => {
            this.conversations.apply(payload);
        }
        Some(Payload::Work(work)) => {
            this.snapshot.work.retain(|previous| previous.id != work.id);
            if work
                .runs
                .iter()
                .any(|run| run.outcome == w::Outcome::Running)
            {
                this.snapshot.work.push(*work);
            }
        }
        Some(Payload::Approval(approval)) => {
            this.snapshot
                .approvals
                .retain(|existing| existing.id != approval.id);
            this.snapshot.approvals.push(*approval);
        }
        Some(Payload::Notice(note))
            if note.companion_id.is_empty() || note.companion_id == this.companion =>
        {
            this.notice = if note.memory_status == w::memory_change_result::Status::Erased {
                "この記憶は消去済みです。".into()
            } else {
                note.text
            };
        }
        Some(Payload::Activation(active)) => {
            if active.companion_id == this.playback.companion && active.device_id != this.local.id {
                this.playback.clear();
            }
            this.snapshot
                .activations
                .retain(|previous| previous.companion_id != active.companion_id);
            this.snapshot.activations.push(*active);
        }
        _ => {}
    }
}
