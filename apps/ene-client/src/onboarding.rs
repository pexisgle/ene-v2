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
use gpui::base::StyledExt;
use gpui::component::input::{Input, InputState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    px,
};

pub(crate) struct Onboarding {
    inputs: crate::settings::ProviderInputs,
    saved: Option<(String, i64)>,
    model: Entity<InputState>,
    filter: Entity<InputState>,
    name: Entity<InputState>,
    speaker_filter: Entity<InputState>,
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
        let pod = cx.entity();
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
        presets: &[w::ProviderPreset],
        selected: Option<&w::Connection>,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let pod = cx.entity();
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
            .child(Self::step_title("1. プロバイダーを接続", theme));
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
                                let pod = pod.clone();
                                pill_button(
                                    format!("onboard-preset-{}", item.label),
                                    item.label.clone(),
                                    ButtonStyle::new(if preset == Some(&item) {
                                        Tone::Soft
                                    } else {
                                        Tone::Ghost
                                    }),
                                    theme,
                                    move |window, cx| {
                                        pod.update(cx, |this, cx| {
                                            this.setup_preset(&item, window, cx)
                                        });
                                    },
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
                send_data: vec!["対話・作業・安全判定の文脈".into()],
                ..Default::default()
            }
        }
    };
    if let Some(endpoint) = edited_endpoint {
        connection.endpoint = endpoint;
    }
    (!connection.endpoint.is_empty()).then_some(connection)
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
