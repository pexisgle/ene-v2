//! The voice card of `この端末`: the microphone, its level, a recording test
//! and a speech probe.

use super::*;
use crate::sound::{TurnMode, VadPause, VadPreset, VadSensitivity, VoiceDiagnostics};
use crate::ui::widgets::{ButtonStyle, StatusTone};

const DEFAULT_PHRASE: &str = "こんにちは。音声をテストしています。";
const PHRASE_PLACEHOLDER: &str = "読み上げテストの文章を入力";
/// The detection presets, in the order the pickers list them.
const SENSITIVITIES: [(&str, VadSensitivity); 3] = [
    ("低（ノイズ耐性）", VadSensitivity::Low),
    ("標準", VadSensitivity::Normal),
    ("高（小さい声）", VadSensitivity::High),
];
const PAUSES: [(&str, VadPause); 3] = [
    ("短め（約0.45秒）", VadPause::Short),
    ("標準（約0.65秒）", VadPause::Normal),
    ("長め（約1.0秒）", VadPause::Long),
];
/// How the gate decides an utterance is finished, in the picker's order.
const TURN_MODES: [(&str, TurnMode); 2] = [
    ("スマートターン（一括・高精度）", TurnMode::SmartTurn),
    ("先読み認識（逐次）", TurnMode::Speculative),
];

pub(crate) struct VoiceTest {
    phrase: Entity<InputState>,
    pub(crate) recording: bool,
    /// Whether auto detection was on before the diagnostic test turned it off.
    restore_auto: bool,
    pub(crate) transcript: String,
}

impl VoiceTest {
    pub(super) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            phrase: line_input(window, cx, PHRASE_PLACEHOLDER, DEFAULT_PHRASE, false),
            recording: false,
            restore_auto: false,
            transcript: String::new(),
        }
    }

    /// Remembers whether the test has to hand auto detection back.
    pub(crate) fn start_test(&mut self, auto: bool) {
        self.restore_auto = auto;
    }

    /// Ends the test, reporting whether auto detection has to be restored.
    pub(crate) fn stop_test(&mut self) -> bool {
        std::mem::take(&mut self.restore_auto)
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
        vad: VadPreset,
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
                    .child(engine_row(voice, theme))
                    .child(widgets::row_frame(
                        true,
                        "入力レベル",
                        None,
                        meter(level, theme),
                        theme,
                    ))
                    .child(mode_row(voice, self.recording, theme, cx))
                    .child(preset_row(
                        PresetRow {
                            id: "voice-sensitivity",
                            title: "検出感度",
                            labels: SENSITIVITIES.map(|(label, _)| label),
                            selected: endpoint_index(&SENSITIVITIES, &vad.sensitivity),
                        },
                        theme,
                        cx,
                        move |window, index, cx| {
                            if let Some((_, sensitivity)) = SENSITIVITIES.get(index) {
                                window.set_vad_sensitivity(*sensitivity, cx);
                            }
                        },
                    ))
                    .child(preset_row(
                        PresetRow {
                            id: "voice-pause",
                            title: "発話終了待ち",
                            labels: PAUSES.map(|(label, _)| label),
                            selected: endpoint_index(&PAUSES, &vad.pause),
                        },
                        theme,
                        cx,
                        move |window, index, cx| {
                            if let Some((_, pause)) = PAUSES.get(index) {
                                window.set_vad_pause(*pause, cx);
                            }
                        },
                    ))
                    .child(speculative_row(vad.speculative, theme, cx))
                    .child(turn_mode_row(vad, theme, cx))
                    .child(aec_row(vad.aec_enabled, theme, cx))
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

/// One picker row of the detection presets.
#[derive(Clone, Copy)]
struct PresetRow {
    id: &'static str,
    title: &'static str,
    labels: [&'static str; 3],
    /// The index of the current choice.
    selected: usize,
}

fn endpoint_index<T: PartialEq>(choices: &[(&'static str, T)], value: &T) -> usize {
    choices
        .iter()
        .position(|(_, choice)| choice == value)
        .unwrap_or(1)
}

/// One detection preset row: a picker over `labels` that reports its index.
fn preset_row(
    row: PresetRow,
    theme: &Theme,
    cx: &Context<Window>,
    on_select: impl Fn(&mut Window, usize, &mut Context<Window>) + 'static,
) -> AnyElement {
    let PresetRow {
        id,
        title,
        labels,
        selected,
    } = row;
    let choices = labels
        .iter()
        .map(|label| Choice::plain((*label).to_owned()))
        .collect();
    let current = labels
        .get(selected)
        .copied()
        .unwrap_or(labels[1])
        .to_owned();
    let select = widgets::deferred_value(cx, move |window, value: &String, _, cx| {
        if let Some(index) = labels.iter().position(|label| label == value) {
            on_select(window, index, cx);
        }
    });
    widgets::row_frame(
        true,
        title,
        None,
        div()
            .w(px(180.))
            .child(Picker {
                id,
                selected: current,
                placeholder: title,
                choices,
                on_select: select,
            })
            .into_any_element(),
        theme,
    )
    .into_any_element()
}

/// The early-hint switch: recognize the pause before the utterance ends.
fn speculative_row(on: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let tone = if on {
        StatusTone::Ok.pill("有効", theme)
    } else {
        StatusTone::Neutral.pill("オフ", theme)
    };
    widgets::row_frame(
        true,
        "先読み音声認識",
        Some(tone),
        crate::ui::widgets::toggle_switch(
            "voice-speculative",
            on,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.set_vad_speculative(!on, cx);
            }),
        ),
        theme,
    )
}

/// How the gate decides an utterance is finished.
fn turn_mode_row(vad: VadPreset, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let select = widgets::deferred_value(cx, move |window, value: &String, _, cx| {
        if let Some((_, mode)) = TURN_MODES.iter().find(|(label, _)| label == value) {
            window.set_vad_turn_mode(*mode, cx);
        }
    });
    let current = TURN_MODES
        .iter()
        .find(|(_, mode)| *mode == vad.turn_mode)
        .map_or(TURN_MODES[0].0, |(label, _)| *label);
    widgets::row_frame(
        true,
        "ターン判定",
        None,
        div()
            .w(px(220.))
            .child(Picker {
                id: "voice-turn-mode",
                selected: current.to_owned(),
                placeholder: "ターン判定",
                choices: TURN_MODES
                    .iter()
                    .map(|(label, _)| Choice::plain((*label).to_owned()))
                    .collect(),
                on_select: select,
            })
            .into_any_element(),
        theme,
    )
    .into_any_element()
}

/// The echo canceller switch, so a reply never opens the gate as speech.
fn aec_row(on: bool, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let tone = if on {
        StatusTone::Ok.pill("有効", theme)
    } else {
        StatusTone::Neutral.pill("オフ", theme)
    };
    widgets::row_frame(
        true,
        "エコーキャンセル (AEC3)",
        Some(tone),
        crate::ui::widgets::toggle_switch(
            "voice-aec",
            on,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.set_vad_aec(!on, cx);
            }),
        ),
        theme,
    )
    .into_any_element()
}

/// The engine badge: which detector and turn detector are actually serving.
fn engine_row(voice: &VoiceDiagnostics, theme: &Theme) -> AnyElement {
    let label = if voice.engine_label.is_empty() {
        "Earshot VAD（モデル準備中...）"
    } else {
        voice.engine_label.as_str()
    };
    let tone = if label.contains("未取得") {
        StatusTone::Danger
    } else if label.contains("Silero") {
        StatusTone::Ok
    } else {
        StatusTone::Neutral
    };
    widgets::row_frame(
        true,
        "検出エンジン",
        None,
        div()
            .flex_1()
            .min_w_0()
            .h_flex()
            .gap(px(8.))
            .child(tone.pill(label.to_owned(), theme))
            .into_any_element(),
        theme,
    )
    .into_any_element()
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

/// The detection mode, the live detection state and the manual microphone test.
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
    let mut controls = div()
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
        ));
    if let Some(pill) = detection_pill(voice, theme) {
        controls = controls.child(pill);
    }
    widgets::row_frame(true, "入力モード", None, controls.into_any_element(), theme)
}

/// What the detector and the recognizer are doing right now, if anything.
fn detection_pill(voice: &VoiceDiagnostics, theme: &Theme) -> Option<AnyElement> {
    if voice.gate_open {
        return Some(StatusTone::Ok.pill("発話検出中", theme));
    }
    if !voice.auto_vad && voice.stt_status.is_empty() {
        return None;
    }
    let label = if voice.stt_status.is_empty() {
        "待機中"
    } else {
        voice.stt_status.as_str()
    };
    let tone = if label.contains("できません") {
        StatusTone::Danger
    } else {
        StatusTone::Neutral
    };
    Some(tone.pill(label.to_owned(), theme))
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
