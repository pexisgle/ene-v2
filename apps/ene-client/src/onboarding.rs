//! First-run setup shown inside the floating pod bubble.
//!
//! Connect a provider, pick the dialogue model and optionally set up a voice.
//! The first two steps are the studio's own provider form and model assignment
//! editor, drawn here so setup and settings save the same way.

use crate::{
    network::Action,
    settings::{Settings, SetupStep},
    ui::{
        dropdown::{Choice, Picker},
        icons::{Icon, icon},
        theme::Theme,
        widgets::{ButtonStyle, StatusTone, Tone, deferred, disclosure_row, pill_button},
    },
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::base::StyledExt;
use gpui::component::input::{Input, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    px,
};

pub(crate) struct Onboarding {
    name: Entity<InputState>,
    name_for: String,
    name_open: bool,
    speaker: Option<String>,
    voice_open: bool,
    busy: bool,
    /// A model setup is running; its success closes the assignment form.
    assigning: bool,
}

impl Onboarding {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            name: cx.new(|cx| InputState::new(window, cx)),
            name_for: String::new(),
            name_open: false,
            speaker: None,
            voice_open: false,
            busy: false,
            assigning: false,
        }
    }

    pub(crate) fn disconnected(&mut self) {
        self.name_for.clear();
        self.busy = false;
        self.assigning = false;
    }

    pub(crate) fn bind_name(
        &mut self,
        companion_id: &str,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if self.name_for != companion_id {
            self.name_for = companion_id.to_owned();
            self.name =
                cx.new(|cx| InputState::new(window, cx).placeholder("変更する場合のみ入力"));
        }
    }

    /// Ends the running setup, reporting whether it assigned the model.
    pub(crate) fn finished(&mut self) -> bool {
        self.busy = false;
        std::mem::take(&mut self.assigning)
    }

    pub(crate) fn started(&mut self, assigning: bool) {
        self.busy = true;
        self.assigning = assigning;
    }

    pub(crate) fn render(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        cx: &Context<Window>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let open = settings.setup_step(&companion.id);
        let step = open.unwrap_or_else(|| settings.setup_needed());
        div()
            .id("onboarding-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .v_flex()
                    .gap(px(10.))
                    .child(header(&theme, cx))
                    .child(match step {
                        SetupStep::Provider => provider_step(settings, open.is_some(), &theme, cx),
                        SetupStep::Model => {
                            self.model_step(settings, companion, open.is_some(), &theme, cx)
                        }
                    })
                    .when(step == SetupStep::Model, |this| {
                        this.child(self.voice_step(
                            settings.presets.iter().find(|p| p.adapter == "voicevox"),
                            companion.models.iter().any(|m| m.role == Role::Synthesis),
                            &theme,
                            cx,
                        ))
                    }),
            )
    }

    fn model_step(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        open: bool,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let section = step_section("2. 対話モデルを選ぶ", StatusTone::Ok, "接続済み", theme);
        if !open {
            return section.child(open_button(SetupStep::Model, "対話モデルを選ぶ", theme, cx));
        }
        let busy = self.busy;
        let chosen = settings.dialogue_choice(cx);
        let companion = companion.clone();
        section
            .child(settings.setup_form(SetupStep::Model, cx))
            .child(div().h_flex().child(disclosure_row(
                "onboard-name",
                format!("コンパニオン名（{}）", companion.name),
                self.name_open,
                theme,
                deferred(cx, |pod, _, cx| {
                    pod.onboarding.name_open = !pod.onboarding.name_open;
                    cx.notify();
                }),
            )))
            .when(self.name_open, |section| {
                section.child(Input::new(&self.name))
            })
            .child(
                div()
                    .h_flex()
                    .gap(px(6.))
                    .child(pill_button(
                        "setup-apply",
                        if busy {
                            "確認中…"
                        } else {
                            "確認して対話を始める"
                        },
                        ButtonStyle::new(Tone::Primary)
                            .icon(Icon::Check)
                            .enabled(!busy && chosen.is_some()),
                        theme,
                        deferred(cx, move |pod, _, cx| {
                            let Some(model) = pod.editor().dialogue_choice(cx) else {
                                return;
                            };
                            let name = value(&pod.onboarding.name, cx);
                            let mut companion = companion.clone();
                            if !name.is_empty() {
                                companion.name = name;
                            }
                            pod.start_setup(Action::SetupModel(companion, model), cx);
                        }),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(theme.ink_placeholder)
                            .child("作業と安全判定にも同じ接続先を使います。"),
                    ),
            )
            .child(div().h_flex().child(open_button(
                SetupStep::Provider,
                "別の接続先を追加",
                theme,
                cx,
            )))
    }

    fn voice_step(
        &self,
        preset: Option<&w::ProviderPreset>,
        configured: bool,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let speakers = preset.map_or(&[][..], |p| p.suggested_models.as_slice());
        let selected = self
            .speaker
            .as_ref()
            .filter(|s| speakers.contains(s))
            .or_else(|| speakers.first())
            .cloned()
            .unwrap_or_default();
        let busy = self.busy;
        let (status, status_label) = if configured {
            (StatusTone::Ok, "設定済み")
        } else if preset.is_some() {
            (StatusTone::Neutral, "未設定")
        } else {
            (StatusTone::Neutral, "候補なし")
        };
        step_section("読み上げ（任意）", status, status_label, theme)
            .when(preset.is_some(), |this| {
                this.child(div().h_flex().child(disclosure_row(
                    "onboard-voice-options",
                    "VOICEVOX の設定",
                    self.voice_open,
                    theme,
                    deferred(cx, |pod, _, cx| {
                        pod.onboarding.voice_open = !pod.onboarding.voice_open;
                        cx.notify();
                    }),
                )))
            })
            .when(preset.is_some() && self.voice_open, |this| {
                this.when(!speakers.is_empty(), |row| {
                    row.child(speaker_picker(speakers, selected.clone(), cx))
                })
                .child(
                    div().h_flex().child(pill_button(
                        "onboard-voicevox",
                        "VOICEVOXを起動して使う",
                        ButtonStyle::new(Tone::Mint)
                            .icon(Icon::Volume2)
                            .enabled(!busy),
                        theme,
                        deferred(cx, move |pod, _, cx| {
                            pod.start_voice_setup(selected.clone(), cx);
                        }),
                    )),
                )
            })
    }
}

fn header(theme: &Theme, cx: &Context<Window>) -> gpui::Div {
    div()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .h_flex()
                .gap(px(6.))
                .child(icon(Icon::Sparkles, 16., theme.accent))
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("対話の準備"),
                ),
        )
        .child(pill_button(
            "onboard-open-settings",
            "接続設定",
            ButtonStyle::new(Tone::Ghost).icon(Icon::Settings),
            theme,
            deferred(cx, |pod, _, cx| {
                pod.show_connections(crate::settings::ConnectionPage::Providers);
                pod.open_settings(cx);
            }),
        ))
}

/// A step with its heading and the state it is in on the trailing edge.
fn step_section(
    label: &'static str,
    status: StatusTone,
    status_label: &'static str,
    theme: &Theme,
) -> gpui::Div {
    div()
        .v_flex()
        .gap(px(6.))
        .pt(px(8.))
        .border_t_1()
        .border_color(theme.border)
        .child(
            div()
                .h_flex()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.accent_soft_fg)
                        .child(label),
                )
                .child(status.pill(status_label, theme)),
        )
}

fn provider_step(
    settings: &Settings,
    open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::Div {
    let section = step_section("1. 接続先を選ぶ", StatusTone::Neutral, "未保存", theme);
    if settings.presets.is_empty() {
        return section
            .child("ホストから接続先の候補を取得できていません。")
            .child(div().h_flex().child(pill_button(
                "onboard-reload",
                "候補を再取得",
                ButtonStyle::new(Tone::Soft),
                theme,
                deferred(cx, |pod, _, cx| pod.apply_settings(Action::Settings, cx)),
            )));
    }
    if !open {
        return section.child(open_button(SetupStep::Provider, "接続先を追加", theme, cx));
    }
    section
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("対話・作業・安全判定の文脈が、この接続先に送信されます。"),
        )
        .child(settings.setup_form(SetupStep::Provider, cx))
}

/// Opens a step's form, replacing whatever the studio had open.
fn open_button(
    step: SetupStep,
    label: &'static str,
    theme: &Theme,
    cx: &Context<Window>,
) -> gpui::AnyElement {
    pill_button(
        match step {
            SetupStep::Provider => "onboard-open-provider",
            SetupStep::Model => "onboard-open-model",
        },
        label,
        ButtonStyle::new(Tone::Soft).icon(Icon::Plug),
        theme,
        deferred(cx, move |pod, window, cx| pod.open_setup(step, window, cx)),
    )
}

fn speaker_picker(
    speakers: &[String],
    selected: String,
    cx: &Context<Window>,
) -> impl IntoElement + use<> {
    let pod = cx.entity();
    Picker {
        id: "onboard-speakers",
        selected,
        placeholder: "話者を選択",
        choices: speakers.iter().cloned().map(Choice::speaker).collect(),
        on_select: move |value: String, _: &mut GpuiWindow, cx: &mut App| {
            pod.update(cx, |pod, cx| {
                pod.onboarding.speaker = Some(value);
                cx.notify();
            });
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_options_keep_the_voicevox_style_id_when_selected() {
        use gpui::component::select::SelectItem;
        for style in ["3:ずんだもん（ノーマル）", "540:追加された話者"] {
            let choice = Choice::speaker(style.to_owned());
            let (id, label) = style.split_once(':').unwrap();
            assert!(id.parse::<u64>().is_ok());
            assert_eq!(choice.title().as_str(), label);
            assert_eq!(choice.value(), style);
            assert_eq!(choice.detail, Some(format!("ID: {id}")));
        }
    }
}
