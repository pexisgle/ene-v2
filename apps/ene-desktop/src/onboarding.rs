use crate::{
    network::{Action, id},
    ui::{
        icons::{Icon, icon},
        theme::Theme,
    },
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::base::Disableable as _;
use gpui::component::{
    button::{Button, ButtonVariants as _},
    input::{Input, InputState},
};
use gpui::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    prelude::FluentBuilder as _, px,
};

pub(crate) struct Onboarding {
    endpoint: Entity<InputState>,
    secret: Entity<InputState>,
    model: Entity<InputState>,
    filter: Entity<InputState>,
    connection_id: String,
    busy: bool,
    preset: crate::provider_choices::Preset,
}

impl Onboarding {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        let preset = crate::provider_choices::CHAT[0];
        let endpoint = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://api.example.org/v1")
                .default_value(preset.endpoint)
        });
        Self {
            endpoint,
            secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("API キー（ローカル接続時は空欄可）")
                    .masked(true)
            }),
            model: cx
                .new(|cx| InputState::new(window, cx).placeholder("モデル ID を入力または選択")),
            filter: cx.new(|cx| InputState::new(window, cx).placeholder("モデルを絞り込み…")),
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

    pub(crate) fn render(
        &self,
        settings: &w::Settings,
        models: &[String],
        companion: &w::Companion,
        cx: &Context<Window>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let selected = settings
            .connections
            .iter()
            .filter(|connection| {
                connection.enabled
                    && matches!(
                        connection.kind.as_known(),
                        Some(
                            w::ProviderKind::OpenaiCompatible
                                | w::ProviderKind::Plugin
                                | w::ProviderKind::Native
                        )
                    )
            })
            .find(|connection| connection.id == self.connection_id)
            .or_else(|| {
                settings.connections.iter().find(|connection| {
                    connection.enabled
                        && matches!(
                            connection.kind.as_known(),
                            Some(
                                w::ProviderKind::OpenaiCompatible
                                    | w::ProviderKind::Plugin
                                    | w::ProviderKind::Native
                            )
                        )
                })
            })
            .cloned();
        let endpoint = self.endpoint.clone();
        let secret = self.secret.clone();
        let busy = self.busy;
        let connection_id = self.connection_id.clone();
        let preset = self.preset;
        let signup_url = preset.signup_url;
        let form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_base()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child("1. プロバイダーを接続"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child("対話・作業・安全判定の文脈が、登録した接続先に送信されます。"),
            )
            .when(selected.is_none(), |form| {
                form.child(div().flex().flex_wrap().gap_1().children(
                    crate::provider_choices::CHAT.iter().copied().map(|item| {
                        Button::new(format!("onboard-preset-{}", item.label))
                            .label(item.label)
                            .when(self.preset.label == item.label, Button::primary)
                            .on_click(cx.listener(move |owner, _, window, cx| {
                                owner.setup_preset(item, window, cx)
                            }))
                    }),
                ))
                .child(Input::new(&endpoint))
                .when(!signup_url.is_empty(), |form| {
                    form.child(
                        div().flex().items_center().justify_between().child(
                            Button::new("onboard-signup")
                                .label(format!("{} の API キーを取得", preset.label))
                                .on_click(move |_, _, cx| {
                                    cx.open_url(signup_url);
                                }),
                        ),
                    )
                })
            })
            .when_some(selected.as_ref(), |form, connection| {
                form.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(theme.bg_blush)
                        .border_1()
                        .border_color(theme.border)
                        .text_sm()
                        .child(format!("{} · {}", connection.name, connection.endpoint)),
                )
            })
            .child(Input::new(&secret))
            .child(
                Button::new("setup-connection")
                    .label(if busy {
                        "処理中…"
                    } else if selected.is_some() {
                        "認証情報を更新してモデル一覧を再取得"
                    } else {
                        "接続を保存してモデルを取得"
                    })
                    .primary()
                    .disabled(busy)
                    .on_click(cx.listener({
                        let selected = selected.clone();
                        move |this, _, window, cx| {
                            let connection = selected.clone().unwrap_or_else(|| w::Connection {
                                id: connection_id.clone(),
                                enabled: true,
                                kind: preset.kind.into(),
                                adapter: preset.adapter.into(),
                                name: preset.label.into(),
                                endpoint: value(&endpoint, cx),
                                send_data: vec!["対話・作業・安全判定の文脈".into()],
                                ..Default::default()
                            });
                            if connection.endpoint.is_empty() {
                                return;
                            }
                            let credential = secret.read(cx).unmask_value().to_string();
                            secret.update(cx, |input, cx| input.set_value("", window, cx));
                            this.start_setup(
                                Action::SetupProvider(
                                    connection,
                                    (!credential.is_empty()).then_some(credential),
                                ),
                                cx,
                            );
                        }
                    })),
            );
        let query = value(&self.filter, cx).to_ascii_lowercase();
        let matched: Vec<String> = models
            .iter()
            .filter(|id| query.is_empty() || id.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect();
        let total_matched = matched.len();
        let selected_model = value(&self.model, cx);
        let items = matched.into_iter().take(40).map(|model_id| {
            let input = self.model.clone();
            let active = selected_model == model_id;
            Button::new(format!("setup-choice-{model_id}"))
                .label(model_id.clone())
                .when(active, Button::primary)
                .on_click(cx.listener(move |_, _, window, cx| {
                    input.update(cx, |input, cx| {
                        input.set_value(model_id.clone(), window, cx)
                    });
                }))
        });
        let model = self.model.clone();
        let companion = companion.clone();
        div()
            .id("onboarding-scroll")
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .child(
                div()
                    .p_4()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.bg_surface)
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(icon(Icon::Sparkles, 18., theme.accent))
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .child("初回セットアップ"),
                                    ),
                            )
                            .child(
                                Button::new("onboard-open-settings")
                                    .label("詳細設定")
                                    .on_click(cx.listener(|owner, _, _, cx| {
                                        owner.open_settings(cx);
                                    })),
                            ),
                    )
                    .child(form)
                    .when_some(selected, |view, selected| {
                        view.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .pt_3()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .child("2. 最初に使うモデルを選択"),
                                        )
                                        .when(!models.is_empty(), |row| {
                                            row.child(
                                                div().text_xs().text_color(theme.ink_muted).child(
                                                    format!(
                                                        "{total_matched} / {} 件",
                                                        models.len()
                                                    ),
                                                ),
                                            )
                                        }),
                                )
                                .when(!models.is_empty(), |section| {
                                    section
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(icon(Icon::Search, 14., theme.ink_muted))
                                                .child(
                                                    div().flex_1().child(Input::new(&self.filter)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("onboard-models-list")
                                                .max_h(px(148.0))
                                                .overflow_y_scroll()
                                                .flex()
                                                .gap_1()
                                                .flex_wrap()
                                                .p_2()
                                                .rounded_md()
                                                .bg(theme.bg_blush)
                                                .border_1()
                                                .border_color(theme.border)
                                                .children(items),
                                        )
                                })
                                .child(Input::new(&model))
                                .child(
                                    Button::new("setup-apply")
                                        .label("接続を確認して対話を始める")
                                        .primary()
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let model = value(&model, cx);
                                            if model.is_empty() {
                                                return;
                                            }
                                            this.start_setup(
                                                Action::SetupModel(
                                                    companion.clone(),
                                                    w::ModelSelection {
                                                        role: Role::Dialogue.into(),
                                                        connection_id: selected.id.clone(),
                                                        model,
                                                        ..Default::default()
                                                    },
                                                ),
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    }),
            )
    }

    pub(crate) fn started(&mut self) {
        self.busy = true;
    }
}
