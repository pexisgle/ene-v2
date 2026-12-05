//! The voice card of `この端末`: the microphone, its level, a recording test
//! and a speech probe.

use super::*;
use crate::sound::VoiceDiagnostics;
use crate::ui::widgets::{ButtonStyle, StatusTone};

const DEFAULT_PHRASE: &str = "こんにちは。音声をテストしています。";
const PHRASE_PLACEHOLDER: &str = "読み上げテストの文章を入力";

pub(crate) struct VoiceTest {
    phrase: Entity<InputState>,
    pub(crate) recording: bool,
    pub(crate) transcript: String,
}

impl VoiceTest {
    pub(super) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            phrase: line_input(window, cx, PHRASE_PLACEHOLDER, DEFAULT_PHRASE, false),
            recording: false,
            transcript: String::new(),
        }
    }

    pub(super) fn rebind(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        let current = self.phrase.read(cx).value();
        let text = if current.is_empty() {
            DEFAULT_PHRASE.into()
        } else {
            current
        };
        self.phrase = line_input(window, cx, PHRASE_PLACEHOLDER, text, false);
    }

    /// The microphone check and the speech probe of `この端末`.
    pub(super) fn card(
        &self,
        voice: &VoiceDiagnostics,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> AnyElement {
        let phrase = self.phrase.clone();
        let level = voice.input_level.min(100) as f32;
        div()
            .w_full()
            .v_flex()
            .gap(px(4.))
            .child(widgets::section_heading("音声", None, theme))
            .child(
                widgets::card(theme)
                    .child(mic_row(voice, theme, cx))
                    .child(widgets::row_frame(
                        true,
                        "入力レベル",
                        None,
                        meter(level, theme),
                        theme,
                    ))
                    .child(mode_row(voice, self.recording, theme, cx))
                    .when(!self.transcript.is_empty(), |card| {
                        card.child(widgets::row_frame(
                            true,
                            "認識結果",
                            None,
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .truncate()
                                .child(self.transcript.clone())
                                .into_any_element(),
                            theme,
                        ))
                    })
                    .child(widgets::row_frame(
                        true,
                        "読み上げ",
                        None,
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_flex()
                            .gap(px(8.))
                            .child(div().flex_1().min_w_0().child(Input::new(&self.phrase)))
                            .child(widgets::action_button(
                                "test-voice",
                                "読み上げ",
                                ButtonStyle::new(Tone::Primary).icon(Icon::Volume2),
                                cx,
                                move |window, _, cx| {
                                    window.test_speech(value(&phrase, cx), cx);
                                },
                            ))
                            .into_any_element(),
                        theme,
                    )),
            )
            .into_any_element()
    }
}

/// The microphone state, its error and the mute toggle.
fn mic_row(voice: &VoiceDiagnostics, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let muted = voice.muted;
    widgets::row_frame(
        false,
        "マイク",
        None,
        div()
            .h_flex()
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
    )
}

/// The detection mode and the manual microphone test.
fn mode_row(
    voice: &VoiceDiagnostics,
    recording: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let modes = ["自動検出", "押して話す"];
    let select = widgets::deferred_value(cx, move |window, value: &String, _, cx| {
        window.set_auto_mic(value == modes[0], cx);
    });
    widgets::row_frame(
        true,
        "入力モード",
        None,
        div()
            .h_flex()
            .flex_wrap()
            .gap(px(8.))
            .child(
                div().w(px(135.)).child(Picker {
                    id: "voice-input-mode",
                    selected: if voice.auto_vad { modes[0] } else { modes[1] }.to_owned(),
                    placeholder: "入力モード",
                    choices: modes
                        .into_iter()
                        .map(|mode| Choice::plain(mode.to_owned()))
                        .collect(),
                    on_select: select,
                }),
            )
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
    )
}

fn mic_pill(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    if voice.mic_error.is_some() {
        return StatusTone::Danger.pill("デバイスエラー", theme);
    }
    if voice.muted {
        return StatusTone::Warn.pill("ミュート中", theme);
    }
    if voice.mic_ready {
        StatusTone::Ok.pill("準備完了", theme)
    } else {
        StatusTone::Idle.pill("未接続", theme)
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
