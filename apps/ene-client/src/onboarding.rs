//! First-run setup shown inside the floating pod bubble.
//!
//! Connect a provider, pick the dialogue model and optionally set up a voice.
//! The first two steps are the studio's own provider form and model assignment
//! editor, drawn here so setup and settings save the same way.

use crate::{
    network::Action,
    settings::{Settings, SetupStep},
    ui::{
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
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Styled as _,
    Window as GpuiWindow, div, px,
};

pub(crate) struct Onboarding {
    name: Entity<InputState>,
    name_for: String,
    name_open: bool,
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

    /// What the first-run setup shows, without the actions pinned below it.
    pub(crate) fn render(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        cx: &Context<Window>,
    ) -> gpui::Div {
        let theme = Theme::strawberry_milk();
        let open = settings.setup_step(&companion.id);
        let step = open.unwrap_or_else(|| settings.setup_needed());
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
                    companion.models.iter().any(|m| m.role == Role::Synthesis),
                    &theme,
                ))
            })
    }

    /// The actions that finish or redirect the setup.
    ///
    /// They sit outside the scrolling form, so they stay reachable however much
    /// the open step asks for. The provider step carries its own save button in
    /// its form, and has nothing to pin.
    pub(crate) fn actions(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        cx: &Context<Window>,
    ) -> Option<gpui::AnyElement> {
        let step = settings
            .setup_step(&companion.id)
            .unwrap_or_else(|| settings.setup_needed());
        if step != SetupStep::Model {
            return None;
        }
        let theme = Theme::strawberry_milk();
        let voiced = companion.models.iter().any(|m| m.role == Role::Synthesis);
        Some(
            div()
                .w_full()
                .v_flex()
                .gap(px(8.))
                .child(self.apply_action(settings, companion, &theme, cx))
                .child(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(open_button(
                            SetupStep::Provider,
                            "別の接続先を追加",
                            &theme,
                            cx,
                        ))
                        .when(!voiced, |row| {
                            row.child(self.voice_action(settings, companion, &theme, cx))
                        }),
                )
                .into_any_element(),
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
                    .text_size(px(11.))
                    .text_color(theme.ink_placeholder)
                    .child("作業と安全判定にも同じ接続先を使います。"),
            )
    }

    /// The action that assigns the chosen dialogue model and ends setup.
    fn apply_action(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::AnyElement {
        let busy = self.busy;
        let chosen = settings.dialogue_choice(cx);
        let companion = companion.clone();
        div()
            .h_flex()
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
            .into_any_element()
    }

    /// The action that installs the reading voice, offered until it is set up.
    fn voice_action(
        &self,
        settings: &Settings,
        companion: &w::Companion,
        theme: &Theme,
        cx: &Context<Window>,
    ) -> gpui::AnyElement {
        let request = w::InstallRequest {
            target: Some(w::ModelRef {
                connection_id: crate::settings::local_connection(settings).into(),
                model_id: "voicevox".into(),
                ..Default::default()
            })
            .into(),
            assign_to: companion.id.clone(),
            role: Role::Synthesis.into(),
            ..Default::default()
        };
        pill_button(
            "onboard-voicevox",
            "規約に同意して VOICEVOX を入れる",
            ButtonStyle::new(Tone::Mint)
                .icon(Icon::Volume2)
                .enabled(!self.busy),
            theme,
            deferred(cx, move |pod, _, cx| {
                pod.apply_settings(Action::Install(request.clone()), cx);
            }),
        )
    }

    fn voice_step(&self, configured: bool, theme: &Theme) -> gpui::Div {
        let (status, status_label) = if configured {
            (StatusTone::Ok, "設定済み")
        } else {
            (StatusTone::Neutral, "未設定")
        };
        let detail = if configured {
            "返事を読み上げます。声はコンパニオンの設定で選べます。"
        } else {
            "VOICEVOX をこの PC に入れて返事を読み上げます（約 2 GB）。利用規約: https://voicevox.hiroshiba.jp/term/"
        };
        step_section("読み上げ（任意）", status, status_label, theme)
            .child(div().text_xs().text_color(theme.ink_muted).child(detail))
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
