//! First-run setup shown inside the floating pod bubble.
//!
//! Three steps, each skippable: connect a provider (with a directly editable
//! endpoint URL and a mask toggle on the key), pick the dialogue model and
//! companion name, then optionally start VOICEVOX and choose a speaker.
//!
//! Both pickers are `gpui-kit` dropdowns over the values the host already
//! knows, so the steps show one search field and one trigger instead of a wall
//! of pills and a second filter box.

use crate::{
    network::{Action, id},
    ui::{
        icons::{Icon, icon},
        theme::Theme,
        widgets::{ButtonStyle, StatusTone, Tone, deferred, pill_button, take_secret},
    },
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::base::StyledExt;
use gpui::component::IndexPath;
use gpui::component::input::{Input, InputState};
use gpui::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, RenderOnce, StatefulInteractiveElement as _, Styled as _,
    Window as GpuiWindow, div, px,
};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

/// Common VOICEVOX styles, offered before a speaker list is fetched.
const SPEAKERS: &[&str] = &[
    "2:四国めたん（ノーマル）",
    "3:ずんだもん（ノーマル）",
    "8:春日部つむぎ（ノーマル）",
    "10:雨晴はう（ノーマル）",
    "9:波音リツ（ノーマル）",
    "14:冥鳴ひまり（ノーマル）",
    "16:九州そら（ノーマル）",
    "67:WhiteCUL（ノーマル）",
    "27:後鬼（人間ver.）",
    "29:No.7（ノーマル）",
    "43:櫻歌ミコ（ノーマル）",
    "46:小夜/SAYO（ノーマル）",
    "47:ナースロボ＿タイプＴ（ノーマル）",
    "54:春歌ナナ（ノーマル）",
    "55:猫使アル（ノーマル）",
    "61:中国うさぎ（ノーマル）",
];

pub(crate) struct Onboarding {
    inputs: crate::settings::ProviderInputs,
    saved: Option<(String, i64)>,
    model: Entity<InputState>,
    name: Entity<InputState>,
    speaker: Option<String>,
    voice_open: bool,
    connection_id: String,
    busy: bool,
    preset: Option<w::ProviderPreset>,
}

impl Onboarding {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            inputs: crate::settings::ProviderInputs::new(
                ("https://api.example.org/v1", ""),
                ("API キー（ローカル接続時は空欄可）", ""),
                window,
                cx,
            ),
            saved: None,
            model: cx
                .new(|cx| InputState::new(window, cx).placeholder("モデル ID を入力または選択")),
            name: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("コンパニオン名")
                    .default_value("ene")
            }),
            speaker: None,
            voice_open: true,
            connection_id: id(),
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
        if let Some(connection) = self.selected(&settings.data) {
            let saved = (connection.id.clone(), connection.revision);
            if self.saved.as_ref() != Some(&saved) {
                self.inputs.select(&connection.endpoint, true, window, cx);
                self.saved = Some(saved);
            }
            self.preset = presets
                .iter()
                .find(|p| {
                    p.roles.contains(&Role::Dialogue.into())
                        && p.kind == connection.kind
                        && p.adapter == connection.adapter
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
        self.inputs.clear_key(window, cx);
        self.idle();
    }

    pub(crate) fn idle(&mut self) {
        self.busy = false;
    }

    pub(crate) fn started(&mut self) {
        self.busy = true;
    }

    /// The VOICEVOX style the user picked, if any.
    pub(crate) fn selected_speaker(&self) -> Option<&str> {
        self.speaker.as_deref()
    }

    pub(crate) fn select_speaker(&mut self, speaker: &str) {
        self.speaker = Some(speaker.to_owned());
    }

    pub(crate) fn skip_voice(&mut self) {
        self.voice_open = false;
        self.speaker = None;
    }

    pub(crate) fn open_voice(&mut self) {
        self.voice_open = true;
    }

    pub(crate) fn secret_handle(&self) -> Entity<InputState> {
        self.inputs.secret.clone()
    }

    /// The first enabled chat connection, or the one this setup created.
    fn selected<'a>(&self, settings: &'a w::Settings) -> Option<&'a w::Connection> {
        let usable = |connection: &&w::Connection| {
            connection.enabled
                && matches!(
                    connection.kind.as_known(),
                    Some(
                        w::ProviderKind::OpenaiCompatible
                            | w::ProviderKind::Plugin
                            | w::ProviderKind::Native
                    )
                )
        };
        settings
            .connections
            .iter()
            .filter(usable)
            .find(|connection| connection.id == self.connection_id)
            .or_else(|| settings.connections.iter().find(usable))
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
        let selected = self.selected(&settings.data).cloned();
        div()
            .id("onboarding-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .v_flex()
            .gap(px(10.))
            .child(self.header(&theme, cx))
            .child(self.provider_step(&settings.presets, selected.as_ref(), &theme, cx))
            .when_some(selected, |this, connection| {
                this.child(
                    self.model_step(
                        settings
                            .models
                            .get(&connection.id)
                            .map_or(&[], Vec::as_slice),
                        &connection,
                        companion,
                        &theme,
                        cx,
                    ),
                )
            })
            .child(
                self.voice_step(
                    settings
                        .presets
                        .iter()
                        .any(|p| p.kind == w::ProviderKind::Voicevox),
                    &theme,
                    cx,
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
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.ink)
                            .child("初回セットアップ"),
                    ),
            )
            .child(pill_button(
                "onboard-open-settings",
                "詳細設定",
                ButtonStyle::new(Tone::Ghost).icon(Icon::Settings),
                theme,
                deferred(cx, |pod, _, cx| pod.open_settings(cx)),
            ))
    }

    fn step_title(label: &'static str, theme: &Theme) -> gpui::Div {
        div()
            .text_xs()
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
        presets: &[w::ProviderPreset],
        selected: Option<&w::Connection>,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let preset = self.preset.as_ref().filter(|p| presets.contains(p));
        let signup = preset
            .filter(|p| p.endpoint == self.inputs.endpoint.read(cx).value().trim())
            .map(|p| p.signup_url.clone())
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
        let busy = self.busy;
        let existing = selected.cloned();
        let section = div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header(
                "1. プロバイダーを接続",
                connection_tone(existing.is_some(), preset.is_some()),
                connection_label(existing.is_some(), preset.is_some()),
                theme,
            ));
        if existing.is_none() && preset.is_none() {
            return section.child("ホストの接続先候補が必要です。詳細設定から再読み込みできます。");
        }
        section
            .when(existing.is_none(), |this| {
                this.child(
                    div().flex().flex_row().flex_wrap().gap(px(4.)).children(
                        presets
                            .iter()
                            .filter(|p| p.roles.contains(&Role::Dialogue.into()))
                            .cloned()
                            .map(|item| {
                                pill_button(
                                    format!("onboard-preset-{}", item.label),
                                    item.label.clone(),
                                    ButtonStyle::new(if preset == Some(&item) {
                                        Tone::Soft
                                    } else {
                                        Tone::Ghost
                                    }),
                                    theme,
                                    deferred(cx, move |pod, window, cx| {
                                        pod.setup_preset(&item, window, cx);
                                    }),
                                )
                            }),
                    ),
                )
            })
            .child(Input::new(&self.inputs.endpoint))
            .child(
                div()
                    .h_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.inputs.secret).mask_toggle()),
                    )
                    .when_some(signup, |this, signup| {
                        this.child(pill_button(
                            "onboard-signup",
                            "キーを取得",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            move |_, cx| cx.open_url(&signup),
                        ))
                    }),
            )
            .child(
                div()
                    .h_flex()
                    .gap(px(6.))
                    .child(pill_button(
                        "setup-connection",
                        if busy {
                            "処理中…"
                        } else if existing.is_some() {
                            "認証情報を更新"
                        } else {
                            "接続を保存してモデルを取得"
                        },
                        ButtonStyle::new(Tone::Primary)
                            .icon(Icon::Plug)
                            .enabled(!busy),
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
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(theme.ink_placeholder)
                            .child("対話・作業・安全判定の文脈が、登録した接続先に送信されます。"),
                    ),
            )
    }

    fn model_step(
        &self,
        models: &[String],
        connection: &w::Connection,
        companion: &w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let connection_id = connection.id.clone();
        let companion = companion.clone();
        let busy = self.busy;
        let selected_model = value(&self.model, cx);
        let picker = (!models.is_empty()).then(|| {
            let model = self.model.clone();
            Dropdown {
                id: "onboard-models",
                selected: selected_model.clone(),
                placeholder: "取得済みの候補から選択",
                choices: models.to_vec(),
                on_select: Box::new(
                    move |value: String, window: &mut GpuiWindow, cx: &mut App| {
                        model.update(cx, |input, cx| input.set_value(value, window, cx));
                    },
                ),
            }
        });
        div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header(
                "2. モデルとコンパニオン名",
                if models.is_empty() {
                    StatusTone::Warn
                } else {
                    StatusTone::Ok
                },
                if models.is_empty() {
                    "候補なし"
                } else {
                    "取得済み"
                },
                theme,
            ))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(format!("{} · {}", connection.name, connection.endpoint)),
            )
            .children(picker)
            .child(Input::new(&self.model))
            .child(Input::new(&self.name))
            .child(
                div()
                    .h_flex()
                    .gap(px(6.))
                    .child(pill_button(
                        "setup-apply",
                        "接続を確認して対話を始める",
                        ButtonStyle::new(Tone::Primary)
                            .icon(Icon::Check)
                            .enabled(!busy),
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
                    ),
            )
    }

    fn voice_step(&self, available: bool, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
        let busy = self.busy;
        let voice_open = self.voice_open;
        let (status, status_label) = if available {
            (StatusTone::Ok, "利用可能")
        } else {
            (StatusTone::Danger, "未検出")
        };
        div()
            .v_flex()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_header(
                "3. 声（任意）",
                status,
                status_label,
                theme,
            ))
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
                            .icon(Icon::Volume2)
                            .enabled(!busy && available),
                        theme,
                        deferred(cx, |pod, _, cx| {
                            let style = pod
                                .onboarding
                                .selected_speaker()
                                .unwrap_or(SPEAKERS[1])
                                .to_owned();
                            pod.start_voice_setup(style, cx);
                        }),
                    ))
                    .when(voice_open, |this| {
                        this.child(pill_button(
                            "onboard-voice-skip",
                            "スキップ",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            deferred(cx, |pod, _, cx| {
                                pod.onboarding.skip_voice();
                                cx.notify();
                            }),
                        ))
                    })
                    .when(!voice_open, |this| {
                        this.child(pill_button(
                            "onboard-voice-open",
                            "話者を選ぶ",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            deferred(cx, |pod, _, cx| {
                                pod.onboarding.open_voice();
                                cx.notify();
                            }),
                        ))
                    }),
            )
            .when(voice_open, |this| this.child(self.speaker_picker(cx)))
    }

    fn speaker_picker(&self, cx: &Context<Window>) -> impl IntoElement {
        let pod = cx.entity();
        Dropdown {
            id: "onboard-speakers",
            selected: self.speaker.clone().unwrap_or_default(),
            placeholder: "話者を選択",
            choices: SPEAKERS
                .iter()
                .map(|speaker| speaker.split_once(':').map_or(*speaker, |(_, label)| label))
                .map(str::to_owned)
                .collect(),
            on_select: Box::new(move |value: String, _: &mut GpuiWindow, cx: &mut App| {
                pod.update(cx, |pod, cx| {
                    pod.onboarding.select_speaker(&value);
                    pod.update_onboarding_style();
                    cx.notify();
                });
            }),
        }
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
        "接続済み"
    } else if preset {
        "未保存"
    } else {
        "候補なし"
    }
}

/// A `gpui-kit` dropdown over a fixed list of string choices.
///
/// It keeps the state keyed by the choices themselves, so a refreshed model
/// list rebuilds the dropdown while an unchanged one keeps its scroll position.
type SelectCallback = Box<dyn Fn(String, &mut GpuiWindow, &mut App) + 'static>;

#[derive(IntoElement)]
struct Dropdown {
    id: &'static str,
    selected: String,
    placeholder: &'static str,
    choices: Vec<String>,
    on_select: SelectCallback,
}

impl RenderOnce for Dropdown {
    fn render(self, window: &mut GpuiWindow, cx: &mut App) -> impl IntoElement {
        let mut hash = DefaultHasher::new();
        self.choices.hash(&mut hash);
        let key = format!("{}-{:x}", self.id, hash.finish());
        let index = self
            .choices
            .iter()
            .position(|item| item == &self.selected)
            .map(IndexPath::new);
        let searchable = self.choices.len() > 8;
        let state = window.use_keyed_state(key, cx, |window, cx| {
            SelectState::new(SearchableVec::new(self.choices), index, window, cx)
                .searchable(searchable)
        });
        let selected = state.read(cx).selected_value();
        if selected.map(String::as_str) != index.map(|_| self.selected.as_str()) {
            state.update(cx, |state, cx| {
                state.set_selected_value(&self.selected, window, cx)
            });
        }
        window.use_keyed_state(("onboard-confirm", state.entity_id()), cx, |window, cx| {
            window.subscribe(&state, cx, move |_, event, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    (self.on_select)(value.clone(), window, cx);
                }
            })
        });
        Select::new(&state)
            .id(self.id)
            .w_full()
            .menu_max_h(px(220.))
            .accessibility_label(self.placeholder)
            .placeholder(if self.selected.is_empty() {
                self.placeholder.into()
            } else {
                self.selected
            })
            .highlight_matches(false)
            .search_placeholder("絞り込み…")
            .empty(|_, _| div().p(px(8.)).text_xs().child("該当する候補がありません"))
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
