//! First-run setup shown inside the floating pod bubble.
//!
//! Connect a provider, pick the dialogue model and optionally set up a voice.

use crate::{
    network::{Action, id},
    ui::{
        dropdown::{Choice, Picker},
        icons::{Icon, icon},
        theme::Theme,
        widgets::{
            ButtonStyle, StatusTone, Tone, deferred, disclosure_row, pill_button, take_secret,
        },
    },
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::base::StyledExt;
use gpui::component::input::{Input, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window as GpuiWindow, div, px,
};

pub(crate) struct Onboarding {
    inputs: crate::settings::ProviderInputs,
    provider_open: bool,
    saved: Option<(String, i64)>,
    model: Entity<InputState>,
    _model_observation: Subscription,
    name: Entity<InputState>,
    name_for: String,
    speaker: Option<String>,
    voice_open: bool,
    manual_model: bool,
    name_open: bool,
    connection_id: String,
    choose_existing: bool,
    busy: bool,
    preset: Option<w::ProviderPreset>,
}

impl Onboarding {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("モデル ID を入力"));
        let model_observation = cx.observe(&model, |_, _, cx| cx.notify());
        Self {
            inputs: crate::settings::ProviderInputs::new(
                ("https://api.example.org/v1", ""),
                ("API キー（ローカル接続時は空欄可）", ""),
                window,
                cx,
            ),
            saved: None,
            provider_open: false,
            model,
            _model_observation: model_observation,
            name: cx.new(|cx| InputState::new(window, cx)),
            name_for: String::new(),
            speaker: None,
            voice_open: false,
            manual_model: false,
            name_open: false,
            connection_id: id(),
            choose_existing: true,
            busy: false,
            preset: None,
        }
    }

    pub(crate) fn sync_presets(
        &mut self,
        settings: &crate::settings::Settings,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        let presets = &settings.presets;
        if let Some(connection) = self.selected(settings) {
            let saved = (connection.id.clone(), connection.revision);
            if self.saved.as_ref() != Some(&saved) {
                self.model
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.inputs.select(&connection.endpoint, true, window, cx);
                self.provider_open = false;
                self.manual_model = false;
                self.saved = Some(saved);
            }
            self.preset = presets
                .iter()
                .find(|p| {
                    p.roles.contains(&Role::Dialogue.into())
                        && p.kind == connection.kind
                        && p.adapter == connection.adapter
                        && p.plugin_id == connection.plugin_id
                        && p.entrypoint == connection.entrypoint
                        && p.endpoint == connection.endpoint
                })
                .cloned();
            return;
        }
        if self.saved.take().is_some() {
            self.preset = None;
            self.inputs.select("", true, window, cx);
        }
        if self
            .preset
            .as_ref()
            .is_some_and(|preset| presets.contains(preset))
        {
            return;
        }
        let mut chat = presets
            .iter()
            .filter(|p| p.roles.contains(&Role::Dialogue.into()));
        let previous = self.preset.take();
        if let Some(preset) = chat
            .clone()
            .find(|p| previous.as_ref().is_some_and(|old| old.label == p.label))
            .or_else(|| chat.next())
        {
            self.select_preset(preset, window, cx);
        }
    }

    pub(crate) fn select_preset(
        &mut self,
        preset: &w::ProviderPreset,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.inputs.select(
            &preset.endpoint,
            self.preset.as_ref() != Some(preset),
            window,
            cx,
        );
        self.preset = Some(preset.clone());
    }

    pub(crate) fn disconnected(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.saved = None;
        self.connection_id = id();
        self.choose_existing = true;
        self.preset = None;
        self.inputs.select("", true, window, cx);
        self.model
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.name_for.clear();
        self.idle();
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

    pub(crate) fn idle(&mut self) {
        self.busy = false;
    }

    pub(crate) fn started(&mut self) {
        self.busy = true;
    }

    pub(crate) fn secret_handle(&self) -> Entity<InputState> {
        self.inputs.secret.clone()
    }

    /// The first enabled chat connection, or the one this setup created.
    fn selected<'a>(&self, settings: &'a crate::settings::Settings) -> Option<&'a w::Connection> {
        let mut candidates = settings
            .data
            .connections
            .iter()
            .filter(|c| settings.offers(c, Role::Dialogue));
        candidates
            .clone()
            .find(|connection| connection.id == self.connection_id)
            .or_else(|| {
                if self.choose_existing {
                    candidates.next()
                } else {
                    None
                }
            })
    }

    /// The connection the provider step would save, including the edited URL.
    fn pending_connection(
        &self,
        selected: Option<&w::Connection>,
        cx: &App,
    ) -> Option<w::Connection> {
        connection_for_setup(
            &self.connection_id,
            selected,
            self.preset.as_ref(),
            self.inputs.edited_endpoint(cx),
        )
    }

    /// The dialogue model and companion name typed into step two.
    fn pending_selection(&self, cx: &App) -> Option<(String, String)> {
        let model = value(&self.model, cx);
        if model.is_empty() {
            return None;
        }
        Some((model, value(&self.name, cx)))
    }

    pub(crate) fn render(
        &self,
        settings: &crate::settings::Settings,
        companion: &w::Companion,
        cx: &Context<Window>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let selected = self.selected(settings).cloned();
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
                    .child(self.header(&theme, cx))
                    .child(self.provider_step(settings, selected.as_ref(), &theme, cx))
                    .when_some(
                        selected.filter(|_| !self.provider_open),
                        |this, connection| {
                            this.child(
                                self.model_step(
                                    settings
                                        .models
                                        .get(&(connection.id.clone(), Role::Dialogue as i32))
                                        .map(Vec::as_slice),
                                    &connection,
                                    companion,
                                    &theme,
                                    cx,
                                ),
                            )
                            .child(self.voice_step(
                                settings.presets.iter().find(|p| {
                                    p.kind == w::ProviderKind::Voicevox || p.plugin_id == "voicevox"
                                }),
                                companion.models.iter().any(|m| m.role == Role::Synthesis),
                                &theme,
                                cx,
                            ))
                        },
                    ),
            )
    }

    fn header(&self, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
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

    fn step_title(label: &'static str, theme: &Theme) -> gpui::Div {
        div()
            .text_sm()
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(theme.accent_soft_fg)
            .child(label)
    }

    /// Step heading with the state this step is in on the trailing edge.
    fn step_header(
        label: &'static str,
        status: StatusTone,
        status_label: &'static str,
        theme: &Theme,
    ) -> gpui::Div {
        div()
            .h_flex()
            .justify_between()
            .gap(px(6.))
            .child(Self::step_title(label, theme))
            .child(status.pill(status_label, theme))
    }

    fn provider_step(
        &self,
        settings: &crate::settings::Settings,
        selected: Option<&w::Connection>,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let presets = &settings.presets;
        let preset = self.preset.as_ref().filter(|p| presets.contains(p));
        let signup = preset
            .filter(|p| p.endpoint == self.inputs.endpoint.read(cx).value().trim())
            .map(|p| p.signup_url.clone())
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
        let busy = self.busy;
        let existing = selected.cloned();
        let mut section = div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header(
                "1. 接続先を選ぶ",
                connection_tone(existing.is_some(), preset.is_some()),
                connection_label(existing.is_some(), preset.is_some()),
                theme,
            ));
        if let Some(connection) = selected {
            section = section.child(div().h_flex().child(disclosure_row(
                "onboard-edit-provider",
                format!("{} の接続情報", connection.name),
                self.provider_open,
                theme,
                deferred(cx, |pod, _, cx| {
                    pod.onboarding.provider_open = !pod.onboarding.provider_open;
                    cx.notify();
                }),
            )));
            if !self.provider_open {
                return section;
            }
        }
        section = section.children(saved_picker(settings, selected, cx));
        if existing.is_none() && preset.is_none() {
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
        section
            .when(existing.is_none(), |this| {
                let pod = cx.entity();
                this.child(Picker {
                    id: "onboard-providers",
                    selected: preset.map_or_else(String::new, |p| p.label.clone()),
                    placeholder: "プロバイダーを選択",
                    choices: presets
                        .iter()
                        .filter(|p| p.roles.contains(&Role::Dialogue.into()))
                        .map(|p| Choice::plain(p.label.clone()))
                        .collect(),
                    on_select: move |label, window, cx| {
                        pod.update(cx, |pod, cx| pod.setup_preset(&label, window, cx));
                    },
                })
            })
            .child(crate::settings::labeled_field(
                "接続先 URL",
                Input::new(&self.inputs.endpoint),
                theme,
            ))
            .child(self.key_field(signup, theme))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child("対話・作業・安全判定の文脈が、この接続先に送信されます。"),
            )
            .child(
                div().h_flex().child(pill_button(
                    "setup-connection",
                    if busy {
                        "処理中…"
                    } else if existing.is_some() {
                        "接続を更新してモデルを取得"
                    } else {
                        "接続を保存してモデルを取得"
                    },
                    ButtonStyle::new(Tone::Primary)
                        .icon(Icon::Plug)
                        .enabled(!busy && !self.inputs.endpoint.read(cx).value().trim().is_empty()),
                    theme,
                    deferred(cx, move |pod, window, cx| {
                        let Some(connection) =
                            pod.onboarding.pending_connection(existing.as_ref(), cx)
                        else {
                            return;
                        };
                        let secret = pod.onboarding.secret_handle();
                        let credential = take_secret(&secret, window, cx);
                        pod.start_setup(Action::SetupProvider(connection, credential), cx);
                    }),
                )),
            )
    }

    fn key_field(&self, signup: Option<String>, theme: &Theme) -> gpui::AnyElement {
        let input = div()
            .h_flex()
            .gap(px(4.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.inputs.secret).mask_toggle()),
            )
            .when_some(signup, |row, url| {
                row.child(pill_button(
                    "onboard-signup",
                    "キーを取得",
                    ButtonStyle::new(Tone::Ghost),
                    theme,
                    move |_, cx| cx.open_url(&url),
                ))
            });
        crate::settings::labeled_field("API キー", input, theme)
    }

    fn model_step(
        &self,
        models: Option<&[String]>,
        connection: &w::Connection,
        companion: &w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let connection_id = connection.id.clone();
        let companion = companion.clone();
        let busy = self.busy;
        let selected_model = value(&self.model, cx);
        let choices = models.unwrap_or_default();
        let manual = choices.is_empty() || self.manual_model;
        let name_label = format!("コンパニオン名（{}）", companion.name);
        let picker = (!manual).then(|| {
            let model = self.model.clone();
            Picker {
                id: "onboard-models",
                selected: selected_model.clone(),
                placeholder: "取得済みの候補から選択",
                choices: choices.iter().cloned().map(Choice::plain).collect(),
                on_select: move |value: String, window: &mut GpuiWindow, cx: &mut App| {
                    model.update(cx, |input, cx| input.set_value(value, window, cx));
                },
            }
        });
        let (tone, label) = match models {
            None => (StatusTone::Neutral, "候補は未取得"),
            Some([]) => (StatusTone::Neutral, "手入力"),
            Some(_) => (StatusTone::Ok, "候補を取得済み"),
        };
        div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header("2. 対話モデルを選ぶ", tone, label, theme))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(connection.endpoint.clone()),
            )
            .children(picker)
            .when(manual, |section| section.child(Input::new(&self.model)))
            .child(
                div()
                    .h_flex()
                    .gap(px(8.))
                    .when(!choices.is_empty(), |row| {
                        row.child(pill_button(
                            "onboard-model-mode",
                            if manual {
                                "一覧から選ぶ"
                            } else {
                                "ID を手入力"
                            },
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            deferred(cx, |pod, _, cx| {
                                pod.onboarding.manual_model = !pod.onboarding.manual_model;
                                cx.notify();
                            }),
                        ))
                    })
                    .child(pill_button(
                        "onboard-fetch-models",
                        if choices.is_empty() {
                            "モデル一覧を取得"
                        } else {
                            "候補を更新"
                        },
                        ButtonStyle::new(Tone::Ghost)
                            .icon(Icon::RefreshCw)
                            .enabled(!busy),
                        theme,
                        deferred(cx, {
                            let id = connection.id.clone();
                            move |pod, _, cx| {
                                pod.apply_settings(Action::Models(id.clone(), Role::Dialogue), cx)
                            }
                        }),
                    )),
            )
            .child(div().h_flex().child(disclosure_row(
                "onboard-name",
                name_label,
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
            .child(self.start_conversation(connection_id, companion, theme, cx))
    }

    fn start_conversation(
        &self,
        connection_id: String,
        companion: w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let busy = self.busy;
        let selected_model = value(&self.model, cx);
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
                    .enabled(!busy && !selected_model.is_empty()),
                theme,
                deferred(cx, move |pod, _, cx| {
                    let Some((model, name)) = pod.onboarding.pending_selection(cx) else {
                        return;
                    };
                    let mut companion = companion.clone();
                    if !name.is_empty() {
                        companion.name = name;
                    }
                    pod.start_setup(
                        Action::SetupModel(
                            companion,
                            w::ModelSelection {
                                role: Role::Dialogue.into(),
                                connection_id: connection_id.clone(),
                                model,
                                ..Default::default()
                            },
                        ),
                        cx,
                    );
                }),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.))
                    .text_color(theme.ink_placeholder)
                    .child("作業と安全判定にも同じ接続先を使います。"),
            )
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
        div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header(
                "読み上げ（任意）",
                status,
                status_label,
                theme,
            ))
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
                    row.child(Self::speaker_picker(speakers, selected.clone(), cx))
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
            choices: speakers
                .iter()
                .map(|speaker| speaker_choice(speaker))
                .collect(),
            on_select: move |value: String, _: &mut GpuiWindow, cx: &mut App| {
                pod.update(cx, |pod, cx| {
                    pod.onboarding.speaker = Some(value);
                    cx.notify();
                });
            },
        }
    }
}

fn saved_picker(
    settings: &crate::settings::Settings,
    selected: Option<&w::Connection>,
    cx: &Context<Window>,
) -> Option<gpui::AnyElement> {
    let mut saved_choices: Vec<_> = settings
        .data
        .connections
        .iter()
        .filter(|c| settings.offers(c, Role::Dialogue))
        .map(|c| Choice {
            value: c.id.clone(),
            label: c.name.clone(),
            detail: Some(c.endpoint.clone()),
        })
        .collect();
    if saved_choices.is_empty() {
        return None;
    }
    saved_choices.push(Choice {
        value: String::new(),
        label: "新しい接続先を追加".to_owned(),
        detail: None,
    });
    let pod = cx.entity();
    Some(
        Picker {
            id: "onboard-saved",
            selected: selected.map_or_else(String::new, |c| c.id.clone()),
            placeholder: "保存した接続先",
            choices: saved_choices,
            on_select: move |choice: String, window: &mut GpuiWindow, cx: &mut App| {
                pod.update(cx, |pod, cx| {
                    if pod.onboarding.busy {
                        return;
                    }
                    pod.onboarding.choose_existing = false;
                    pod.onboarding.connection_id = if choice.is_empty() { id() } else { choice };
                    pod.sync_setup(window, cx);
                    cx.notify();
                });
            },
        }
        .into_any_element(),
    )
}

fn speaker_choice(speaker: &str) -> Choice {
    let label = speaker.split_once(':').map_or(speaker, |(_, label)| label);
    Choice {
        value: speaker.to_owned(),
        label: label.to_owned(),
        detail: None,
    }
}

/// The status tone of the provider step: saved, waiting or without candidates.
fn connection_tone(saved: bool, preset: bool) -> StatusTone {
    if saved {
        StatusTone::Ok
    } else if preset {
        StatusTone::Neutral
    } else {
        StatusTone::Warn
    }
}

/// The label that matches [`connection_tone`].
fn connection_label(saved: bool, preset: bool) -> &'static str {
    if saved {
        "保存済み"
    } else if preset {
        "未保存"
    } else {
        "候補なし"
    }
}

fn connection_for_setup(
    id: &str,
    saved: Option<&w::Connection>,
    preset: Option<&w::ProviderPreset>,
    edited_endpoint: Option<String>,
) -> Option<w::Connection> {
    let mut connection = match saved {
        Some(saved) => saved.clone(),
        None => {
            let preset = preset?;
            w::Connection {
                id: id.to_owned(),
                enabled: true,
                plugin_id: preset.plugin_id.clone(),
                entrypoint: preset.entrypoint.clone(),
                kind: preset.kind,
                adapter: preset.adapter.clone(),
                name: preset.label.clone(),
                endpoint: preset.endpoint.clone(),
                options_json: preset.options_json.clone(),
                ..Default::default()
            }
        }
    };
    if let Some(endpoint) = edited_endpoint {
        connection.endpoint = endpoint;
    }
    (!connection.endpoint.is_empty()).then_some(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_options_keep_the_voicevox_style_id_when_selected() {
        use gpui::component::select::SelectItem;
        for style in ["3:ずんだもん（ノーマル）", "540:追加された話者"] {
            let choice = speaker_choice(style);
            let (id, label) = style.split_once(':').unwrap();
            assert!(id.parse::<u64>().is_ok());
            assert_eq!(choice.title().as_str(), label);
            assert_eq!(choice.value(), style);
        }
    }

    #[test]
    fn setup_uses_the_saved_receiver_until_the_user_edits_its_endpoint() {
        let preset = w::ProviderPreset {
            kind: w::ProviderKind::Native.into(),
            adapter: "first".into(),
            endpoint: "https://catalog.example".into(),
            ..Default::default()
        };
        let saved = w::Connection {
            id: "saved".into(),
            kind: w::ProviderKind::OpenaiCompatible.into(),
            endpoint: "https://saved.example/custom".into(),
            revision: 7,
            ..Default::default()
        };
        assert_eq!(
            connection_for_setup("new", Some(&saved), Some(&preset), None),
            Some(saved.clone())
        );
        let custom = "https://edited.example/v1";
        let edited =
            connection_for_setup("new", Some(&saved), Some(&preset), Some(custom.into())).unwrap();
        assert_eq!(
            edited,
            w::Connection {
                endpoint: custom.into(),
                ..saved
            }
        );
        let new = connection_for_setup("new", None, Some(&preset), Some(custom.into())).unwrap();
        assert_eq!(new.endpoint, custom);
        assert_eq!(new.adapter, preset.adapter);
        assert_eq!(
            connection_for_setup("new", None, Some(&preset), None)
                .unwrap()
                .endpoint,
            preset.endpoint
        );
    }
}
