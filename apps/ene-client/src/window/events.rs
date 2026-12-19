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
        Update::Event(event) => apply_event(this, event, window),
        Update::History(id, before, page) => this.conversations.history(id, before, page),
        Update::Settings(settings) => {
            this.settings.replace_data(settings);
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
        Update::AvatarScale(companion, percent) => {
            this.local.avatar.set(companion, percent);
            this.persist();
        }
        Update::Voice(diagnostics) => this.voice = diagnostics,
        Update::Transcription { text, is_final } => {
            this.voice.interim_text = if is_final { String::new() } else { text };
        }
        Update::Voices(voices) => this.settings.voices = voices,
        Update::Models {
            connection,
            role,
            list,
        } => {
            this.settings.receive_models(connection, role, list);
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
        Update::RemoteHost(endpoint) => {
            this.settings.remote_current = endpoint;
            this.notice = "既定のホスト接続先を保存しました。".into();
        }
        Update::Speaking | Update::Caption => {}
        Update::AudioError(message) => this.notice = message,
        Update::Notice(text) => this.notice = text,
        Update::SendResult { message_id, error } => {
            if let Some(draft) = &mut this.draft
                && draft.request.message_id == message_id
            {
                if let Some(error) = error {
                    draft.sending = false;
                    this.notice = error;
                } else {
                    if this.companion == draft.request.companion_id
                        && value(&this.input, cx) == draft.input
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
        Update::SetupFinished => {
            if this.onboarding.finished() {
                this.settings.close_setup(&this.companion);
            }
        }
        Update::SetupFailed(text) => {
            this.onboarding.finished();
            this.notice = text;
        }
    }
    cx.notify();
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
        window.onboarding.disconnected();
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
    // A new connection rebuilds the conversations from its snapshot.
    window.conversations = Default::default();
}

/// Grants screen control at the host once this device declares it after the
/// switch was turned on here.
fn grant_declared_input(this: &mut Window) {
    if !this.grant_input {
        return;
    }
    let declared = this
        .snapshot
        .devices
        .iter()
        .filter(|device| device.id == this.local.id)
        .flat_map(|device| &device.capabilities)
        .find(|entry| {
            entry
                .capability
                .as_option()
                .is_some_and(|capability| capability.name == "desktop.input")
        });
    let Some(entry) = declared else {
        return;
    };
    this.grant_input = false;
    if !entry.granted {
        this.submit(Action::Grant(w::CapabilityGrant {
            device_id: this.local.id.clone(),
            name: "desktop.input".into(),
            granted: true,
            ..Default::default()
        }));
    }
}

fn apply_event(this: &mut Window, event: w::Event, window: &mut GpuiWindow) {
    match event.payload {
        Some(Payload::Snapshot(snapshot)) => {
            this.conversations.restore_snapshot(&snapshot);
            this.snapshot = *snapshot;
            grant_declared_input(this);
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
            if let Payload::Turn(turn) = &payload
                && this.minimized_for.as_ref() == Some(&turn.companion_id)
            {
                this.minimized_for = None;
                window.activate_window();
            }
            this.conversations.apply(payload);
        }
        Some(Payload::HistoryErased(_)) => {
            this.conversations = Default::default();
            if !this.companion.is_empty() {
                this.submit(Action::History(this.companion.clone(), 0));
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
            this.notice = note.text;
        }
        Some(Payload::Activation(active)) => {
            if active.companion_id == this.playback.companion() && active.device_id != this.local.id
            {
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
