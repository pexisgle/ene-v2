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

    pub(crate) fn apply_settings(&mut self, action: Action, cx: &mut Context<Self>) {
        match &action {
            Action::Eyes(value) => {
                self.local.eyes = *value;
                self.persist();
            }
            Action::Input(value) => {
                self.local.input = *value;
                self.persist();
            }
            _ => {}
        }
        self.submit(action);
        cx.notify();
    }

    pub(crate) fn editor(&mut self) -> &mut Settings {
        &mut self.settings
    }
}

impl Window {
    pub(crate) fn toggle_voice_test(&mut self, cx: &mut Context<Self>) {
        let recording = !self.settings.voice.recording;
        if let Some(capture) = self.microphone() {
            if recording {
                capture.automatic.store(false, Ordering::Relaxed);
                capture.diagnostic.store(true, Ordering::Relaxed);
                capture.held.store(true, Ordering::Relaxed);
            } else {
                capture.held.store(false, Ordering::Relaxed);
                capture.diagnostic.store(false, Ordering::Relaxed);
            }
            self.settings.voice.recording = recording;
        }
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

    pub(crate) fn pick_save_path_for_field(
        &mut self,
        field_index: usize,
        suggested: String,
        window: &mut GpuiWindow,
        cx: &mut Context<Self>,
    ) {
        let directory = directories::UserDirs::new()
            .and_then(|dirs| dirs.document_dir().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let selection = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |owner, cx| {
            if let Ok(Ok(Some(path))) = selection.await {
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
                let bounds = gpui::Bounds::centered(None, gpui::size(px(860.), px(680.)), cx);
                let opened = gpui::open_window(
                    gpui::WindowOptions {
                        window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                        titlebar: Some(gpui::TitlebarOptions {
                            title: Some("設定 — ene".into()),
                            ..Default::default()
                        }),
                        focus: true,
                        ..Default::default()
                    },
                    cx,
                    move |window, cx| cx.new(|cx| SettingsWindow::new(source, window, cx)),
                );
                match opened {
                    Ok((handle, _)) => owner.update(cx, |owner, _| {
                        owner.settings_window = Some(handle);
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
}

impl SettingsWindow {
    fn new(owner: Entity<Window>, window: &mut GpuiWindow, cx: &mut Context<Self>) -> Self {
        owner.update(cx, |owner, cx| {
            owner.settings.bind_window(window, cx);
        });
        let observe = cx.observe(&owner, |_, _, cx| cx.notify());
        Self {
            owner,
            _observe: observe,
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
                .bg(theme.bg_blush)
                .text_color(theme.ink)
                .child(owner.settings.render(
                    cx,
                    &owner.snapshot,
                    &owner.companion,
                    &owner.local,
                    owner.managed_host,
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
                            .child(
                                div()
                                    .id("settings-dismiss-notice")
                                    .cursor_pointer()
                                    .p_1()
                                    .child(icon(Icon::Close, 14., theme.amber_fg))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.notice.clear();
                                        cx.notify();
                                    })),
                            ),
                    )
                })
        })
    }
}
