use super::*;

pub(super) fn apply_update(
    this: &mut Window,
    update: Update,
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    match update {
        Update::Connection(value) => connection(this, value),
        Update::Event(event) => apply_event(this, event),
        Update::History(id, before, page) => {
            let timeline = this.history.entry(id).or_default();
            if timeline.next_before.is_none() || timeline.next_before == Some(before) {
                timeline.next_before = Some(page.next_before);
            }
            for message in page.messages {
                timeline.messages.entry(message.position).or_insert(message);
            }
        }
        Update::Settings(settings) => this.settings.data = settings,
        Update::ClientPlugins(paths) => {
            this.local.plugins = paths;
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
        Update::Models { connection, ids } => {
            if let Some(connection) = connection {
                this.settings.models.insert(connection, ids);
            }
        }
        Update::McpTools(tools) => {
            let count = tools.len();
            this.settings.mcp_tools = tools;
            this.notice = format!("公開可能な MCP ツールを {count} 件取得しました。");
        }
        Update::PreviewReply(result) => {
            this.settings.preview_pending = false;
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
        Update::Probe { connection, result } => this.settings.record_probe(connection, result),
        Update::RemoteHost(endpoint) => {
            this.settings.remote_current = endpoint;
            this.notice = if this.settings.remote_current.is_some() {
                "遠隔ホスト設定を保存しました。次回の起動で遠隔 HTTPS ホストへ接続します。".into()
            } else {
                "ローカルホスト（自動検出）に戻しました。".into()
            };
        }
        Update::BargeIn => this.playback.interrupt(),
        Update::Audio(audio) => {
            if this.local.speaker && this.playback.push(&audio).is_err() {
                this.notice = "音声出力を開けません。".into();
            }
            return;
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

fn connection(window: &mut Window, connected: bool) {
    window.connected = connected;
    window.ever_connected |= connected;
    if connected {
        window.submit(Action::Settings);
        return;
    }
    window.onboarding.idle();
    window.settings.preview_pending = false;
    window.settings.models.clear();
    if let Some(draft) = &mut window.draft {
        draft.sending = false;
    }
    window.playback.clear();
    window.voice.reset();
    window.voice.stt_status = "未接続".into();
    window.working = None;
    window.partial.clear();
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
        this.history.clear();
    }
    this.cursor = Some(cursor);
    match event.payload {
        Some(Payload::Snapshot(snapshot)) => {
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
        Some(Payload::Message(message)) => {
            this.history
                .entry(message.companion_id.clone())
                .or_default()
                .messages
                .insert(message.position, *message);
        }
        Some(Payload::Delta(delta))
            if delta.companion_id == this.companion
                && this.working.as_deref() == Some(&delta.turn_id) =>
        {
            if delta.reset {
                this.partial.clear();
            } else {
                this.partial.push_str(&delta.text);
            }
        }
        Some(Payload::Turn(turn)) if turn.companion_id == this.companion => {
            if turn.outcome == w::Outcome::Running {
                this.working = Some(turn.turn_id.clone());
                this.partial.clear();
            } else if this.working.as_deref() == Some(&turn.turn_id) {
                this.working = None;
                this.partial.clear();
            }
        }
        Some(Payload::Work(work)) => {
            this.snapshot.work.retain(|previous| previous.id != work.id);
            this.snapshot.work.push(*work);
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
            this.notice = note.text;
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
