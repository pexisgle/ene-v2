//! `音声テスト`: the seven-stage live STT pipeline and the TTS phrase probe.
//!
//! The stage rows mirror the microphone path one step at a time, so a silent
//! pipeline shows exactly where the audio stops.

use super::*;
use crate::sound::VoiceDiagnostics;
use crate::ui::widgets::ButtonStyle;

const DEFAULT_PHRASE: &str = "こんにちは。音声をテストしています。";

pub(crate) struct VoiceTest {
    phrase: Entity<InputState>,
    pub(crate) recording: bool,
    pub(crate) transcript: String,
}

impl VoiceTest {
    pub(super) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            phrase: Self::phrase_input(window, cx, DEFAULT_PHRASE),
            recording: false,
            transcript: String::new(),
        }
    }

    fn phrase_input(
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
        text: &str,
    ) -> Entity<InputState> {
        let text = text.to_owned();
        cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("読み上げテストの文章を入力")
                .default_value(text)
        })
    }

    pub(super) fn rebind(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        let current = self.phrase.read(cx).value().to_string();
        let text = if current.is_empty() {
            DEFAULT_PHRASE.to_owned()
        } else {
            current
        };
        self.phrase = Self::phrase_input(window, cx, &text);
    }

    pub(super) fn render(
        &self,
        _settings: &Settings,
        voice: &VoiceDiagnostics,
        cx: &Context<Window>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(widgets::chapter_header(
                "音声テスト",
                "声が入らないときは、どの段で止まっているかをここで確かめられます。",
                &theme,
            ))
            .child(widgets::section_heading(
                "声を聞き取る（STT）",
                None,
                &theme,
            ))
            .child(self.stt_card(voice, &theme, cx))
            .child(widgets::section_heading(
                "声で読み上げる（TTS）",
                None,
                &theme,
            ))
            .child(self.tts_card(&theme, cx))
    }

    /// The seven pipeline stages, each as one hairline row.
    fn stt_card(
        &self,
        voice: &VoiceDiagnostics,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> AnyElement {
        let history = voice.history.clone();
        let rows = div()
            .w_full()
            .flex()
            .flex_col()
            .child(mic_stage(voice, theme, cx))
            .child(level_stage(voice, theme))
            .child(mode_stage(voice, self.recording, theme, cx))
            .child(gate_stage(voice, theme))
            .child(send_stage(voice, theme))
            .child(connection_stage(voice, theme))
            .child(interim_stage(voice, theme))
            .child(recognized_header(&history, theme, cx))
            .children(recognized_rows(&history, theme));
        widgets::card(theme).child(rows).into_any_element()
    }

    fn tts_card(&self, theme: &Theme, cx: &Context<Window>) -> AnyElement {
        let phrase = self.phrase.clone();
        widgets::card(theme)
            .p(px(16.))
            .gap(px(10.))
            .child(widgets::labeled_field(
                "読み上げる文",
                Input::new(&self.phrase),
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .child(widgets::action_button(
                        "voice-clear-transcript",
                        "結果を消去",
                        ButtonStyle::new(Tone::Ghost).icon(Icon::Trash),
                        cx,
                        |window, _, cx| window.clear_voice_history(cx),
                    ))
                    .child(widgets::action_button(
                        "test-voice",
                        "テスト文を読み上げ",
                        ButtonStyle::new(Tone::Primary).icon(Icon::Volume),
                        cx,
                        move |window, _, cx| {
                            window.test_speech(value(&phrase, cx), cx);
                        },
                    )),
            )
            .when(!self.transcript.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .rounded(px(10.))
                        .bg(theme.mint_soft)
                        .px(px(10.))
                        .py(px(6.))
                        .text_xs()
                        .text_color(theme.mint_fg)
                        .child(format!("認識結果: {}", self.transcript)),
                )
            })
            .into_any_element()
    }
}

/// The microphone state, its error and the mute toggle.
fn mic_stage(voice: &VoiceDiagnostics, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let muted = voice.muted;
    stage_row(
        "1. マイク",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(mic_pill(voice, theme))
            .when(voice.mic_error.is_some(), |row| {
                row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.danger_fg)
                        .child(voice.mic_status()),
                )
            })
            .child(widgets::action_button(
                "voice-mic-toggle",
                if muted {
                    "ミュート解除"
                } else {
                    "ミュート"
                },
                ButtonStyle::new(Tone::Ghost).icon(if muted { Icon::Mic } else { Icon::MicOff }),
                cx,
                |window, _, cx| window.toggle_microphone_mute(cx),
            ))
            .into_any_element(),
        theme,
        false,
    )
}

/// The live input level meter.
fn level_stage(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    let level = voice.input_level.min(100) as f32;
    stage_row(
        "2. 入力レベル",
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(meter(level, theme))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(format!("{level:.0}%")),
            )
            .into_any_element(),
        theme,
        true,
    )
}

/// The detection mode and the manual microphone test.
fn mode_stage(
    voice: &VoiceDiagnostics,
    recording: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let vad = voice.auto_vad;
    stage_row(
        "3. 入力モード",
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(widgets::action_button(
                "voice-mode-vad",
                "VAD（自動検出）",
                ButtonStyle::new(if vad { Tone::Primary } else { Tone::Ghost }),
                cx,
                |window, _, cx| window.set_auto_mic(true, cx),
            ))
            .child(widgets::action_button(
                "voice-mode-manual",
                "手動（押して話す）",
                ButtonStyle::new(if vad { Tone::Ghost } else { Tone::Primary }),
                cx,
                |window, _, cx| window.set_auto_mic(false, cx),
            ))
            .child(widgets::action_button(
                "test-mic",
                if recording {
                    "録音を停止して認識"
                } else {
                    "マイクをテスト"
                },
                ButtonStyle::new(if recording { Tone::Mint } else { Tone::Soft }).icon(Icon::Mic),
                cx,
                |window, _, cx| window.toggle_voice_test(cx),
            ))
            .into_any_element(),
        theme,
        true,
    )
}

/// Whether voice activity detection currently holds the gate open.
fn gate_stage(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    let pill = if voice.gate_open {
        crate::ui::widgets::status_pill("検出中", Some(theme.mint), theme.mint_soft, theme.mint_fg)
    } else {
        crate::ui::widgets::status_pill(
            "待機中",
            Some(theme.ink_placeholder),
            theme.bg_blush,
            theme.ink_muted,
        )
    };
    stage_row("4. 発話の検出", pill, theme, true)
}

/// How many bytes reached the host.
fn send_stage(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    let sent = voice.bytes_sent > 0;
    stage_row(
        "5. ホストへの送信",
        crate::ui::widgets::status_pill(
            format!("送信 {} バイト", voice.bytes_sent),
            Some(if sent {
                theme.mint
            } else {
                theme.ink_placeholder
            }),
            if sent {
                theme.mint_soft
            } else {
                theme.bg_blush
            },
            if sent { theme.mint_fg } else { theme.ink_muted },
        ),
        theme,
        true,
    )
}

/// Which transcription connection the host answered with.
fn connection_stage(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    stage_row(
        "6. 音声認識の接続",
        crate::ui::widgets::status_pill(
            voice.stt_status.clone(),
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        ),
        theme,
        true,
    )
}

/// The interim transcript the recognizer is still refining.
fn interim_stage(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    let interim = if voice.interim_text.is_empty() {
        "—".to_owned()
    } else {
        voice.interim_text.clone()
    };
    stage_row(
        "7. 聞き取り中",
        div()
            .flex_1()
            .min_w_0()
            .text_sm()
            .text_color(theme.ink_muted)
            .truncate()
            .child(interim)
            .into_any_element(),
        theme,
        true,
    )
}

fn mic_pill(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    if voice.mic_error.is_some() {
        return crate::ui::widgets::status_pill(
            "デバイスエラー",
            Some(theme.danger),
            theme.danger_soft,
            theme.danger_fg,
        );
    }
    if voice.muted {
        return crate::ui::widgets::status_pill(
            "ミュート中",
            Some(theme.amber),
            theme.amber_soft,
            theme.amber_fg,
        );
    }
    if voice.mic_ready {
        crate::ui::widgets::status_pill(
            "準備完了",
            Some(theme.mint),
            theme.mint_soft,
            theme.mint_fg,
        )
    } else {
        crate::ui::widgets::status_pill(
            "未接続",
            Some(theme.ink_placeholder),
            theme.bg_blush,
            theme.ink_muted,
        )
    }
}

fn meter(level: f32, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .h(px(8.))
        .rounded_full()
        .bg(theme.bg_blush)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative((level / 100.).clamp(0., 1.)))
                .rounded_full()
                .bg(if level > 1.0 {
                    theme.mint
                } else {
                    theme.ink_placeholder
                }),
        )
        .into_any_element()
}

fn stage_row(
    label: &'static str,
    value: AnyElement,
    theme: &Theme,
    top_border: bool,
) -> AnyElement {
    div()
        .w_full()
        .when(top_border, |this| {
            this.border_t_1().border_color(theme.border)
        })
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child(label),
        )
        .child(value)
        .into_any_element()
}

fn recognized_header(history: &[String], theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink_muted)
                .child("認識された文"),
        )
        .child(widgets::action_button(
            "voice-history-clear",
            "消去",
            ButtonStyle::new(Tone::Ghost)
                .icon(Icon::Trash)
                .enabled(!history.is_empty()),
            cx,
            |window, _, cx| window.clear_voice_history(cx),
        ))
        .into_any_element()
}

fn recognized_rows(history: &[String], theme: &Theme) -> Vec<AnyElement> {
    if history.is_empty() {
        return vec![
            div()
                .px(px(16.))
                .py(px(12.))
                .text_xs()
                .text_color(theme.ink_muted)
                .child("まだ認識結果はありません。話しかけてから少し待つと、確定した文がここに出ます。")
                .into_any_element(),
        ];
    }
    history
        .iter()
        .rev()
        .take(8)
        .map(|line| {
            div()
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .text_sm()
                .text_color(theme.ink)
                .child(line.clone())
                .into_any_element()
        })
        .collect()
}
