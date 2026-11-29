//! First-run setup shown inside the floating pod bubble.
//!
//! Three steps, each skippable: connect a provider (with a directly editable
//! endpoint URL and a mask toggle on the key), pick the dialogue model and
//! companion name, then optionally start VOICEVOX and choose a speaker.

mod model;
mod voice;

use crate::{
    network::{Action, id},
    ui::{
        icons::{Icon, icon},
        theme::Theme,
        widgets::{ButtonStyle, Tone, pill_button},
    },
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::component::input::{Input, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    px,
};

pub(crate) struct Onboarding {
    endpoint: Entity<InputState>,
    secret: Entity<InputState>,
    model: Entity<InputState>,
    filter: Entity<InputState>,
    name: Entity<InputState>,
    speaker_filter: Entity<InputState>,
    speaker: Option<String>,
    voice_open: bool,
    connection_id: String,
    busy: bool,
    preset: crate::provider_choices::Preset,
}

impl Onboarding {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        let preset = crate::provider_choices::CHAT[0];
        Self {
            endpoint: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("https://api.example.org/v1")
                    .default_value(preset.endpoint)
            }),
            secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("API キー（ローカル接続時は空欄可）")
                    .masked(true)
            }),
            model: cx
                .new(|cx| InputState::new(window, cx).placeholder("モデル ID を入力または選択")),
            filter: cx.new(|cx| InputState::new(window, cx).placeholder("モデルを絞り込み…")),
            name: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("コンパニオン名")
                    .default_value("ene")
            }),
            speaker_filter: cx.new(|cx| InputState::new(window, cx).placeholder("話者を検索…")),
            speaker: None,
            voice_open: true,
            connection_id: id(),
            busy: false,
            preset,
        }
    }

    pub(crate) fn select_preset(
        &mut self,
        preset: crate::provider_choices::Preset,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.preset = preset;
        self.endpoint
            .update(cx, |input, cx| input.set_value(preset.endpoint, window, cx));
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
        self.secret.clone()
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
        let edited = value(&self.endpoint, cx);
        let mut connection = selected.cloned().unwrap_or_else(|| w::Connection {
            id: self.connection_id.clone(),
            enabled: true,
            kind: self.preset.kind.into(),
            adapter: self.preset.adapter.into(),
            name: self.preset.label.into(),
            send_data: vec!["対話・作業・安全判定の文脈".into()],
            ..Default::default()
        });
        if !edited.is_empty() {
            connection.endpoint = edited;
        }
        (!connection.endpoint.is_empty()).then_some(connection)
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
        settings: &w::Settings,
        models: &std::collections::BTreeMap<String, Vec<String>>,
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
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(self.header(&theme, cx))
            .child(self.provider_step(selected.as_ref(), &theme, cx))
            .when_some(selected, |this, connection| {
                this.child(self.model_step(
                    models.get(&connection.id).map_or(&[], Vec::as_slice),
                    &connection,
                    companion,
                    &theme,
                    cx,
                ))
            })
            .child(self.voice_step(&theme, cx))
    }

    fn header(&self, theme: &Theme, cx: &Context<Window>) -> gpui::Div {
        let pod = cx.entity();
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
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
                move |_, cx| {
                    pod.update(cx, Window::open_settings);
                },
            ))
    }

    fn step_title(label: &'static str, theme: &Theme) -> gpui::Div {
        div()
            .text_xs()
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(theme.accent_soft_fg)
            .child(label)
    }

    fn provider_step(
        &self,
        selected: Option<&w::Connection>,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let pod = cx.entity();
        let signup = self.preset.signup_url;
        let busy = self.busy;
        let existing = selected.cloned();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pt(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .child(Self::step_title("1. プロバイダーを接続", theme))
            .when(existing.is_none(), |this| {
                this.child(div().flex().flex_row().flex_wrap().gap(px(4.)).children(
                    crate::provider_choices::CHAT.iter().copied().map(|item| {
                        let pod = pod.clone();
                        pill_button(
                            format!("onboard-preset-{}", item.label),
                            item.label,
                            ButtonStyle::new(if self.preset.label == item.label {
                                Tone::Soft
                            } else {
                                Tone::Ghost
                            }),
                            theme,
                            move |window, cx| {
                                pod.update(cx, |this, cx| this.setup_preset(item, window, cx));
                            },
                        )
                    }),
                ))
            })
            .child(Input::new(&self.endpoint))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.secret).mask_toggle()),
                    )
                    .when(!signup.is_empty(), |this| {
                        this.child(pill_button(
                            "onboard-signup",
                            "キーを取得",
                            ButtonStyle::new(Tone::Ghost),
                            theme,
                            move |_, cx| cx.open_url(signup),
                        ))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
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
                        move |window, cx| {
                            let connection = {
                                let state = pod.read(cx);
                                state.onboarding.pending_connection(existing.as_ref(), cx)
                            };
                            let Some(connection) = connection else {
                                return;
                            };
                            let secret = pod.read(cx).onboarding.secret_handle();
                            let credential = take_credential(&secret, window, cx);
                            pod.update(cx, |this, cx| {
                                this.start_setup(Action::SetupProvider(connection, credential), cx);
                            });
                        },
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
}

/// Reads the API key field and clears it once it is handed to the host.
fn take_credential(
    secret: &Entity<InputState>,
    window: &mut GpuiWindow,
    cx: &mut App,
) -> Option<String> {
    let value = secret.read(cx).unmask_value().to_string();
    if value.is_empty() {
        return None;
    }
    secret.update(cx, |input, cx| input.set_value("", window, cx));
    Some(value)
}
