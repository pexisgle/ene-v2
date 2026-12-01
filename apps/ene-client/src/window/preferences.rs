//! Settings-window lifecycle and the host mutations the studio triggers.
//!
//! The studio talks to the host through [`Action`]s, but the actions that only
//! touch this process (pod visibility, voice history, remote target) are
//! implemented here so a switch can act without a round trip.

use super::*;

impl Window {
    pub(crate) fn setup_preset(
        &mut self,
        preset: crate::provider_choices::Preset,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        self.onboarding.select_preset(preset, window, cx);
        cx.notify();
    }

    pub(crate) fn start_setup(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.submit(action) {
            self.onboarding.started();
            self.notice.clear();
        }
        cx.notify();
    }

    pub(crate) fn start_voice_setup(&mut self, style: String, cx: &mut Context<Self>) {
        if let Some(companion) = super::layout::onboarding_companion(self) {
            self.start_setup(
                Action::SetupVoice {
                    companion: companion.id.clone(),
                    style,
                },
                cx,
            );
        }
    }

    pub(crate) fn update_onboarding_style(&mut self) {
        voice::apply_voice_speaker(self);
    }

    pub(crate) fn preview_character(
        &mut self,
        row: Option<String>,
        profile: w::Profile,
        model: w::ModelSelection,
        cx: &mut Context<Self>,
    ) {
        let id = uuid::Uuid::new_v4();
        let request = w::PreviewRequest {
            profile: Some(profile).into(),
            model: Some(model).into(),
            input: "初対面です。簡単に自己紹介をお願いします。".into(),
            ..Default::default()
        };
        if self.submit(Action::Preview(id, request)) {
            self.settings.preview_pending = Some(id);
            self.settings.preview_row = row;
            self.settings.preview_reply.clear();
        }
        cx.notify();
    }

    pub(crate) fn set_device_access(
        &mut self,
        eyes: Option<bool>,
        input: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        self.local.eyes = eyes.unwrap_or(self.local.eyes);
        self.local.input = input.unwrap_or(self.local.input);
        self.access
            .send_modify(|access| access.set(self.local.eyes, self.local.input));
        self.persist();
        cx.notify();
    }

    pub(crate) fn apply_settings(&mut self, action: Action, cx: &mut Context<Self>) {
        self.submit(action);
        cx.notify();
    }

    pub(crate) fn editor(&mut self) -> &mut Settings {
        &mut self.settings
    }

    /// Switches the chapter the studio shows.
    pub(crate) fn switch_chapter(&mut self, chapter: crate::settings::Chapter) {
        self.settings.set_chapter(chapter);
    }
}

impl Window {
    /// Shows or hides the floating pod without leaving the studio.
    pub(crate) fn toggle_pod(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.pod_window else {
            return;
        };
        let visible = self.pod_visible;
        let _applied = handle.update(cx, |_, window, _| {
            if visible {
                window.minimize_window();
            } else {
                window.activate_window();
            }
        });
        self.pod_visible = !visible;
        cx.notify();
    }

    /// Flips the speech output and keeps the persisted flag in step.
    pub(crate) fn toggle_speaker_with(&mut self, cx: &mut Context<Self>) {
        voice::toggle_speaker(self);
        cx.notify();
    }

    pub(crate) fn set_stop_host_on_exit(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let previous = self.local.stop_host_on_exit;
        self.local.stop_host_on_exit = enabled;
        if self.local.save(&self.config).is_err() {
            self.local.stop_host_on_exit = previous;
            self.notice = "終了時のホスト設定を保存できませんでした。".into();
        }
        cx.notify();
    }

    /// Turns always-on voice detection on or off.
    pub(crate) fn set_auto_mic(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if voice::auto_mic(self) != enabled {
            voice::toggle_auto_mic(self, cx);
        }
    }

    /// Clears the recognized-sentence log and the diagnostic transcript.
    pub(crate) fn clear_voice_history(&mut self, cx: &mut Context<Self>) {
        self.voice.clear_history();
        self.voice.interim_text.clear();
        self.settings.voice.transcript.clear();
        cx.notify();
    }

    /// Asks every configured voice connection for its speakers.
    pub(crate) fn request_speakers(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .settings
            .data
            .connections
            .iter()
            .filter(|connection| connection.kind == w::ProviderKind::Voicevox)
            .map(|connection| connection.id.clone())
            .collect();
        if ids.is_empty() {
            self.notice = "VOICEVOX の接続を先に追加してください。".into();
            cx.notify();
            return;
        }
        for id in ids {
            self.submit(Action::Models(id));
        }
        cx.notify();
    }

    /// Saves FullAccess without reopening the free-text policy editor.
    pub(crate) fn toggle_full_access(&mut self, value: bool, cx: &mut Context<Self>) {
        let mut policy = (*self.settings.data.policy).clone();
        policy.full_access = value;
        self.apply_settings(
            Action::Policy(w::PolicyChange {
                mutation: mutation(policy.revision),
                policy: Some(policy).into(),
                ..Default::default()
            }),
            cx,
        );
    }

    /// Adds or removes the one-click `work.*` allow rule.
    pub(crate) fn toggle_work_rule(&mut self, allow: bool, cx: &mut Context<Self>) {
        if !allow {
            let digest = self
                .settings
                .data
                .rules
                .iter()
                .find(|rule| rule.digest == "op:work.*")
                .map(|rule| rule.digest.clone());
            if let Some(id) = digest {
                self.apply_settings(
                    Action::DeleteRule(w::DeleteRequest {
                        mutation: mutation(1),
                        id,
                        ..Default::default()
                    }),
                    cx,
                );
            }
            return;
        }
        self.apply_settings(
            Action::PutRule(w::RuleChange {
                mutation: mutation(0),
                rule: Some(w::Rule {
                    digest: "op:work.*".into(),
                    operation: "work.*".into(),
                    allow: true,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            }),
            cx,
        );
    }

    pub(crate) fn toggle_voice_test(&mut self, cx: &mut Context<Self>) {
        let recording = !self.settings.voice.recording;
        if voice::microphone(self).is_none() {
            self.settings.voice.recording = false;
            cx.notify();
            return;
        }
        self.settings.voice.recording = recording;
        if let Some(capture) = self.capture.as_ref() {
            capture.automatic.store(false, Ordering::Relaxed);
            capture.diagnostic.store(recording, Ordering::Relaxed);
            capture.held.store(recording, Ordering::Relaxed);
            self.voice.muted = capture.muted.load(Ordering::Relaxed);
        }
        cx.notify();
    }

    pub(crate) fn toggle_microphone_mute(&mut self, cx: &mut Context<Self>) {
        let muted = !self.voice.muted;
        let _opened = voice::microphone(self);
        if let Some(capture) = self.capture.as_ref() {
            capture.muted.store(muted, Ordering::Relaxed);
        }
        self.voice.muted = muted;
        cx.notify();
    }

    pub(crate) fn test_speech(&mut self, text: String, cx: &mut Context<Self>) {
        if !text.is_empty() && !self.companion.is_empty() {
            self.submit(Action::TestSpeech(self.companion.clone(), text));
        }
        cx.notify();
    }

    pub(crate) fn choose_workspace(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("作業フォルダーを選ぶ".into()),
        });
        cx.spawn(async move |owner, cx| {
            if let Ok(Ok(Some(mut paths))) = selection.await
                && let Some(path) = paths.pop()
            {
                let _closed = owner.update(cx, |owner, cx| {
                    owner.apply_settings(Action::Workspace(path), cx)
                });
            }
        })
        .detach();
    }

    pub(crate) fn pick_path_for_field(
        &mut self,
        field_index: usize,
        options: gpui::PathPromptOptions,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        let selection = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |owner, cx| {
            if let Ok(Ok(Some(mut paths))) = selection.await
                && let Some(path) = paths.pop()
            {
                let text = path.to_string_lossy().into_owned();
                let _closed = owner.update_in(cx, |owner, window, cx| {
                    owner
                        .settings
                        .set_field_value(field_index, text, window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn confirm_reset(&self, window: &mut GpuiWindow, cx: &mut Context<Self>) {
        if self.managed_host {
            confirm(
                window,
                cx,
                "会話・作業履歴と記憶を消去しますか？",
                Some("実行中の作業は終了します。"),
                "消去",
                Action::ResetHistory,
            );
        }
    }

    pub(crate) fn confirm_action(
        &self,
        prompt: (&str, Option<&str>, &str),
        action: Action,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        confirm(window, cx, prompt.0, prompt.1, prompt.2, action);
    }

    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.submit(Action::Settings);
        cx.spawn(async move |owner, cx| {
            cx.update(|cx| {
                let Some(owner) = owner.upgrade() else { return };
                if let Some(handle) = owner.read(cx).settings_window
                    && handle
                        .update(cx, |_, window, _| window.activate_window())
                        .is_ok()
                {
                    return;
                }
                let source = owner.clone();
                let bounds = settings_window_bounds(cx);
                let opened = gpui::open_window(
                    gpui::WindowOptions {
                        window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                        window_min_size: Some(gpui::size(px(680.), px(480.))),
                        window_decorations: Some(gpui::WindowDecorations::Client),
                        app_id: Some("ene-client".into()),
                        titlebar: None,
                        focus: true,
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| cx.new(|cx| SettingsWindow::new(source, window, cx)),
                );
                match opened {
                    Ok((handle, _)) => owner.update(cx, |owner, cx| {
                        owner.settings_window = Some(handle);
                        cx.notify();
                    }),
                    Err(_) => owner.update(cx, |owner, cx| {
                        owner.notice = "設定ウィンドウを開けませんでした。".into();
                        cx.notify();
                    }),
                }
            });
        })
        .detach();
    }
}

/// The studio opens on the left so the centred avatar stays unobstructed.
fn settings_window_bounds(cx: &gpui::App) -> gpui::Bounds<gpui::Pixels> {
    let default_size = gpui::size(px(820.), px(720.));
    if let Some(display) = cx.primary_display() {
        let visible = display.bounds();
        let width = px(820.).min((visible.size.width - px(96.)).max(px(680.)));
        let height = px(740.).min((visible.size.height - px(96.)).max(px(480.)));
        if visible.size.width >= px(1240.) {
            return gpui::Bounds::new(
                gpui::point(visible.origin.x + px(48.), visible.origin.y + px(44.)),
                gpui::size(width, height),
            );
        }
        return gpui::Bounds::centered(Some(display.id()), gpui::size(width, height), cx);
    }
    gpui::Bounds::centered(None, default_size, cx)
}

fn confirm(
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
    message: &str,
    detail: Option<&str>,
    confirm_label: &str,
    action: Action,
) {
    let choice = window.prompt(
        gpui::PromptLevel::Warning,
        message,
        detail,
        &["キャンセル", confirm_label],
        cx,
    );
    cx.spawn(async move |owner, cx| {
        if choice.await == Ok(1) {
            let _closed = owner.update(cx, |owner, cx| owner.apply_settings(action, cx));
        }
    })
    .detach();
}

struct SettingsWindow {
    owner: Entity<Window>,
    _observe: Subscription,
    _inputs: [Subscription; 2],
}

impl SettingsWindow {
    fn new(owner: Entity<Window>, window: &mut GpuiWindow, cx: &mut Context<Self>) -> Self {
        let inputs = owner.update(cx, |owner, cx| {
            let config = owner.config.clone();
            owner.settings.bind_window(window, cx, &config);
            owner.settings.remote_inputs()
        });
        let observe = cx.observe(&owner, |_, _, cx| cx.notify());
        Self {
            owner,
            _observe: observe,
            _inputs: inputs.map(|input| cx.observe(&input, |_, _, cx| cx.notify())),
        }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut GpuiWindow, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let font = resolve_ui_font_family(cx);
        self.owner.update(cx, |owner, cx| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .font_family(font)
                .bg(theme.bg_surface)
                .text_color(theme.ink)
                .child(owner.settings.render(
                    cx,
                    &owner.voice,
                    &owner.snapshot,
                    crate::settings::Studio {
                        companion_id: &owner.companion,
                        local: &owner.local,
                        watch_available: owner.watch_available,
                        managed: owner.managed_host,
                        pod_visible: owner.pod_visible,
                    },
                ))
                .when(!owner.notice.is_empty(), |content| {
                    content.child(
                        div()
                            .px_4()
                            .py_2()
                            .bg(theme.amber_soft)
                            .text_color(theme.amber_fg)
                            .border_t_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().flex_1().text_sm().child(owner.notice.clone()))
                            .when(owner.settings_conflict, |bar| {
                                bar.child(
                                    div()
                                        .id("settings-reload")
                                        .cursor_pointer()
                                        .p_1()
                                        .child("再読み込み")
                                        .on_click(cx.listener(|owner, _, _, cx| {
                                            owner.settings_conflict = false;
                                            owner.notice.clear();
                                            owner.submit(Action::Settings);
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                div()
                                    .id("settings-dismiss-notice")
                                    .cursor_pointer()
                                    .p_1()
                                    .child(icon(Icon::Close, 14., theme.amber_fg))
                                    .on_click(cx.listener(|owner, _, _, cx| {
                                        owner.notice.clear();
                                        cx.notify();
                                    })),
                            ),
                    )
                })
        })
    }
}
