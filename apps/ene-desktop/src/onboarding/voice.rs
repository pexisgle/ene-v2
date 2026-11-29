//! Step three of onboarding: the optional VOICEVOX quick launch and speaker.

use super::*;

/// Common VOICEVOX styles, offered before a speaker list is fetched.
const SPEAKERS: &[&str] = &[
    "四国めたん（ノーマル）",
    "ずんだもん（ノーマル）",
    "春日部つむぎ（ノーマル）",
    "雨晴はう（ノーマル）",
    "波音リツ（ノーマル）",
    "冥鳴ひまり（ノーマル）",
    "九州そら（ノーマル）",
    "WhiteCUL（ノーマル）",
    "後鬼（ノーマル）",
    "No.7（ノーマル）",
    "櫻歌ミコ（ノーマル）",
    "小夜/SAYO（ノーマル）",
    "ナースロボ＿タイプＴ（ノーマル）",
    "春歌ナナ（ノーマル）",
    "猫使アル（ノーマル）",
    "中国うさぎ（ノーマル）",
];

impl Onboarding {
    pub(super) fn voice_step(&self, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
        let launch = cx.entity();
        let skip = cx.entity();
        let open = cx.entity();
        let busy = self.busy;
        let voice_open = self.voice_open;
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Onboarding::step_title("3. 声（任意）", theme))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.))
                    .child(pill_button(
                        "onboard-voicevox",
                        "VOICEVOXを起動して使う",
                        ButtonStyle::new(Tone::Mint)
                            .icon(Icon::Volume)
                            .enabled(!busy),
                        theme,
                        move |_, cx| {
                            let connection = voicevox_connection(id());
                            launch.update(cx, |this, cx| {
                                this.start_setup(Action::SetupProvider(connection, None), cx);
                            });
                        },
                    ))
                    .when(voice_open, |this| {
                        this.child(pill_button(
                            "onboard-voice-skip",
                            "スキップ",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            move |_, cx| {
                                skip.update(cx, |this, cx| {
                                    this.onboarding.skip_voice();
                                    cx.notify();
                                });
                            },
                        ))
                    })
                    .when(!voice_open, |this| {
                        this.child(pill_button(
                            "onboard-voice-open",
                            "話者を選ぶ",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            move |_, cx| {
                                open.update(cx, |this, cx| {
                                    this.onboarding.open_voice();
                                    cx.notify();
                                });
                            },
                        ))
                    }),
            )
            .when(voice_open, |this| {
                this.child(self.speaker_picker(theme, cx))
            })
    }

    fn speaker_picker(&self, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
        let pod = cx.entity();
        let query = value(&self.speaker_filter, cx).to_ascii_lowercase();
        let chosen = self.speaker.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(Input::new(&self.speaker_filter))
            .child(
                div()
                    .id("onboard-speakers")
                    .max_h(px(96.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.))
                    .children(
                        SPEAKERS
                            .iter()
                            .filter(|speaker| {
                                query.is_empty() || speaker.to_ascii_lowercase().contains(&query)
                            })
                            .map(|speaker| {
                                let pod = pod.clone();
                                let label = (*speaker).to_owned();
                                let active = chosen.as_deref() == Some(*speaker);
                                pill_button(
                                    format!("onboard-speaker-{speaker}"),
                                    *speaker,
                                    ButtonStyle::new(if active { Tone::Soft } else { Tone::Ghost }),
                                    theme,
                                    move |_, cx| {
                                        let label = label.clone();
                                        pod.update(cx, |this, cx| {
                                            this.onboarding.select_speaker(&label);
                                            cx.notify();
                                        });
                                    },
                                )
                            }),
                    ),
            )
    }
}

/// The local VOICEVOX connection the quick launch registers.
fn voicevox_connection(id: String) -> w::Connection {
    let preset = crate::provider_choices::VOICEVOX;
    w::Connection {
        id,
        enabled: true,
        kind: preset.kind.into(),
        adapter: preset.adapter.into(),
        name: preset.label.into(),
        endpoint: preset.endpoint.into(),
        send_data: vec!["読み上げる文章".into()],
        ..Default::default()
    }
}
