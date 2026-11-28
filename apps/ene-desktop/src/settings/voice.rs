use super::*;

const DEFAULT_PHRASE: &str = "こんにちは。音声をテストしています。";

pub(crate) struct VoiceTest {
    phrase: Entity<InputState>,
    pub(crate) recording: bool,
    pub(crate) level: u32,
    pub(crate) transcript: String,
}

impl VoiceTest {
    pub(super) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        let phrase = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("読み上げテストの文章を入力")
                .default_value(DEFAULT_PHRASE)
        });
        Self {
            phrase,
            recording: false,
            level: 0,
            transcript: String::new(),
        }
    }

    pub(super) fn rebind(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        let current = self.phrase.read(cx).value().to_string();
        let text = if current.is_empty() {
            DEFAULT_PHRASE.to_owned()
        } else {
            current
        };
        self.phrase = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("読み上げテストの文章を入力")
                .default_value(text)
        });
    }

    pub(super) fn render(&self, cx: &Context<Window>) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let phrase = self.phrase.clone();
        let bar_width = (self.level.min(100) as f32 / 100.0) * 280.0;
        let detected = self.level >= 2;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(theme.bg_surface)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Mic, 16., theme.accent))
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child("音声認識（マイク）テスト"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child("話しかけて入力レベルと文字起こし結果を確認できます。"),
                    )
                    .child(
                        div().flex().items_center().gap_2().child(
                            Button::new("test-mic")
                                .label(if self.recording {
                                    "録音を停止して認識"
                                } else {
                                    "マイクをテスト"
                                })
                                .when(self.recording, Button::primary)
                                .on_click(
                                    cx.listener(|owner, _, _, cx| owner.toggle_voice_test(cx)),
                                ),
                        ),
                    )
                    .when(self.recording, |view| {
                        view.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .w(px(280.0))
                                        .h(px(10.0))
                                        .rounded_full()
                                        .bg(theme.bg_blush)
                                        .border_1()
                                        .border_color(theme.border)
                                        .overflow_hidden()
                                        .child(
                                            div().h_full().w(px(bar_width.max(4.0))).bg(
                                                if detected { theme.mint } else { theme.accent },
                                            ),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if detected {
                                            theme.mint_fg
                                        } else {
                                            theme.ink_muted
                                        })
                                        .child(format!(
                                            "入力レベル {}% · {}",
                                            self.level,
                                            if detected {
                                                "発話を検出"
                                            } else {
                                                "待機中"
                                            }
                                        )),
                                ),
                        )
                    })
                    .when(!self.transcript.is_empty(), |view| {
                        view.child(
                            div()
                                .p_3()
                                .rounded_lg()
                                .bg(theme.bg_blush)
                                .border_1()
                                .border_color(theme.border)
                                .text_sm()
                                .child(format!("認識結果: {}", self.transcript)),
                        )
                    }),
            )
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .bg(theme.bg_surface)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(Icon::Volume, 16., theme.accent))
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child("音声合成（読み上げ）テスト"),
                            ),
                    )
                    .child(Input::new(&self.phrase))
                    .child(
                        div().flex().child(
                            Button::new("test-voice")
                                .label("テスト文を読み上げ")
                                .primary()
                                .on_click(cx.listener(move |owner, _, _, cx| {
                                    owner.test_speech(value(&phrase, cx), cx);
                                })),
                        ),
                    ),
            )
    }
}
