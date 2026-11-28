mod administration;
mod companions;
mod connections;
mod forms;
mod plugins_section;
mod save;
mod voice;

use connections::is_mcp;

use crate::{
    network::{Action, mutation},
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
    input::{Input, InputState, Textarea, TextareaState},
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    px,
};
use std::path::PathBuf;

const ROLES: &[(Role, &str)] = &[
    (Role::Dialogue, "対話"),
    (Role::Work, "作業"),
    (Role::Perception, "知覚"),
    (Role::Reflection, "記憶の整理"),
    (Role::Policy, "安全判定"),
    (Role::Embedding, "埋め込み"),
    (Role::Synthesis, "音声合成"),
    (Role::Transcription, "音声認識"),
];

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Chapter {
    #[default]
    Companions,
    Connections,
    Voice,
    Device,
}

#[derive(Clone, Copy)]
pub(super) enum Form {
    Provider,
    Character,
    Companion,
    Credential,
    Role,
    Policy,
    Rule,
    Plugin,
    ClientPlugin,
    Package,
}

pub(super) enum FieldInput {
    Line(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl FieldInput {
    pub(super) fn text(&self, cx: &App) -> String {
        match self {
            Self::Line(input) => input.read(cx).value().trim().to_owned(),
            Self::Multi(area) => area.read(cx).value().trim().to_owned(),
        }
    }

    pub(super) fn unmask(&self, cx: &App) -> String {
        match self {
            Self::Line(input) => input.read(cx).unmask_value().to_string(),
            Self::Multi(area) => area.read(cx).value().to_string(),
        }
    }

    pub(super) fn set(&self, text: String, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        match self {
            Self::Line(input) => input.update(cx, |input, cx| input.set_value(text, window, cx)),
            Self::Multi(area) => area.update(cx, |area, cx| area.set_value(text, window, cx)),
        }
    }

    pub(super) fn render(&self) -> gpui::AnyElement {
        match self {
            Self::Line(input) => Input::new(input).into_any_element(),
            Self::Multi(area) => Textarea::new(area).into_any_element(),
        }
    }
}

pub(super) struct FieldSpec {
    pub label: &'static str,
    pub value: String,
    pub multiline: bool,
    pub rows: usize,
    pub masked: bool,
}

impl FieldSpec {
    pub(super) fn line(label: &'static str, value: String) -> Self {
        Self {
            label,
            value,
            multiline: false,
            rows: 1,
            masked: false,
        }
    }

    pub(super) fn masked(label: &'static str, value: String) -> Self {
        Self {
            label,
            value,
            multiline: false,
            rows: 1,
            masked: true,
        }
    }

    pub(super) fn multi(label: &'static str, value: String, rows: usize) -> Self {
        Self {
            label,
            value,
            multiline: true,
            rows,
            masked: false,
        }
    }
}

pub(crate) struct Settings {
    pub data: w::Settings,
    pub models: Vec<String>,
    pub mcp_tools: Vec<String>,
    pub preview_reply: String,
    pub audit: Vec<w::AuditEntry>,
    pub(crate) voice: voice::VoiceTest,
    chapter: Chapter,
    form: Option<Form>,
    fields: Vec<(&'static str, FieldInput)>,
    connection: w::Connection,
    character: w::Character,
    companion: w::Companion,
    provider: w::ProviderKind,
    all_mcp_tools: bool,
    role: Role,
    full_access: bool,
    rule_allow: bool,
    export_profile: bool,
    export_avatar: bool,
    export_voice: bool,
}

impl Settings {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            data: w::Settings::default(),
            models: Vec::new(),
            mcp_tools: Vec::new(),
            preview_reply: String::new(),
            audit: Vec::new(),
            voice: voice::VoiceTest::new(window, cx),
            chapter: Chapter::Connections,
            form: None,
            fields: Vec::new(),
            connection: w::Connection::default(),
            character: w::Character::default(),
            companion: w::Companion::default(),
            provider: w::ProviderKind::OpenaiCompatible,
            all_mcp_tools: false,
            role: Role::Dialogue,
            full_access: false,
            rule_allow: true,
            export_profile: true,
            export_avatar: true,
            export_voice: true,
        }
    }

    /// Rebinds persistent settings inputs (like VoiceTest phrase) to the SettingsWindow itself
    /// so keyboard focus and typing always work inside the settings window.
    pub(crate) fn bind_window(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.voice.rebind(window, cx);
        self.form = None;
        self.fields.clear();
    }

    pub(crate) fn set_field_value(
        &self,
        index: usize,
        text: String,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if let Some((_, input)) = self.fields.get(index) {
            input.set(text, window, cx);
        }
    }

    pub(crate) fn render(
        &self,
        cx: &mut Context<Window>,
        snapshot: &w::Snapshot,
        companion_id: &str,
        local: &crate::Local,
        managed: bool,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let chapters = [
            (Chapter::Companions, "コンパニオン", Icon::Heart),
            (Chapter::Connections, "接続", Icon::Plug),
            (Chapter::Voice, "音声テスト", Icon::Volume),
            (Chapter::Device, "この端末", Icon::Sliders),
        ];
        let sidebar = div()
            .w(px(176.0))
            .flex_none()
            .h_full()
            .bg(theme.bg_milk)
            .border_r_1()
            .border_color(theme.border_title)
            .p_3()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .px_2()
                    .py_2()
                    .mb_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::Sparkles, 16., theme.accent))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme.accent_soft_fg)
                            .child("ene 設定"),
                    ),
            )
            .children(chapters.into_iter().map(|(chapter, label, kind)| {
                let active = self.chapter == chapter;
                div()
                    .id(gpui::SharedString::from(format!("chapter-{label}")))
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(if active {
                        theme.bg_surface
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        theme.border
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if active {
                        theme.accent_soft_fg
                    } else {
                        theme.ink_muted
                    })
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .child(icon(
                        kind,
                        15.,
                        if active {
                            theme.accent
                        } else {
                            theme.ink_muted
                        },
                    ))
                    .child(div().text_sm().child(label))
                    .on_click(cx.listener(move |window, _, _, cx| {
                        let editor = window.editor();
                        editor.chapter = chapter;
                        editor.form = None;
                        editor.fields.clear();
                        cx.notify();
                    }))
            }));
        let content = match self.chapter {
            Chapter::Companions => {
                companions::render(self, snapshot, companion_id, cx).into_any_element()
            }
            Chapter::Connections => {
                connections::render(self, snapshot, companion_id, cx).into_any_element()
            }
            Chapter::Voice => self.voice.render(cx).into_any_element(),
            Chapter::Device => {
                administration::device_chapter(self, snapshot, companion_id, local, managed, cx)
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(sidebar)
            .child(
                div()
                    .id("settings-body")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .children(self.form.map(|form| self.form(form, cx)))
                    .child(content),
            )
    }

    pub(super) fn open(
        &mut self,
        form: Form,
        specs: impl IntoIterator<Item = FieldSpec>,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.form = Some(form);
        self.fields = specs
            .into_iter()
            .map(|spec| {
                let input = if spec.multiline {
                    FieldInput::Multi(cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .rows(spec.rows)
                            .placeholder(spec.label)
                            .default_value(spec.value)
                    }))
                } else {
                    FieldInput::Line(cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(spec.label)
                            .default_value(spec.value)
                            .masked(spec.masked)
                    }))
                };
                (spec.label, input)
            })
            .collect();
    }

    pub(super) fn edit_provider(
        &mut self,
        provider: w::Connection,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.provider = provider
            .kind
            .as_known()
            .filter(|kind| *kind != w::ProviderKind::Unspecified)
            .unwrap_or(w::ProviderKind::OpenaiCompatible);
        self.all_mcp_tools = provider.mcp_tools.all;
        let mut env_lines: Vec<String> = provider
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        env_lines.sort();
        let mut header_lines: Vec<String> = provider
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        header_lines.sort();
        let fields = [
            FieldSpec::line("名前", provider.name.clone()),
            FieldSpec::line("URL", provider.endpoint.clone()),
            FieldSpec::line("コマンド", provider.command.clone()),
            FieldSpec::multi("引数（1行に1つ）", provider.args.join("\n"), 3),
            FieldSpec::line("プラグイン ID", provider.plugin_id.clone()),
            FieldSpec::line("エントリーポイント", provider.entrypoint.clone()),
            FieldSpec::line(
                "認証用環境変数",
                provider.credential_env.clone().unwrap_or_default(),
            ),
            FieldSpec::line(
                "許可するツール名（カンマ区切り）",
                provider.mcp_tools.names.join(", "),
            ),
            FieldSpec::line("アダプター ID", provider.adapter.clone()),
            FieldSpec::multi("詳細設定（JSON）", provider.options_json.clone(), 2),
            FieldSpec::line("作業ディレクトリ（cwd）", provider.cwd.clone()),
            FieldSpec::multi(
                "環境変数（KEY=VALUE を改行区切り）",
                env_lines.join("\n"),
                3,
            ),
            FieldSpec::line(
                "秘密情報を渡す環境変数名（secret_env_var）",
                provider.secret_env_var.clone(),
            ),
            FieldSpec::line(
                "認証ヘッダー名（空欄時は Bearer）",
                provider.auth_header.clone(),
            ),
            FieldSpec::multi(
                "カスタムヘッダー（Name: Value を改行区切り）",
                header_lines.join("\n"),
                3,
            ),
        ];
        self.connection = provider;
        self.open(Form::Provider, fields, window, cx);
    }

    pub(super) fn edit_character(
        &mut self,
        character: w::Character,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        let profile = &character.profile;
        let fields = [
            FieldSpec::line("名前", profile.name.clone()),
            FieldSpec::multi("人格の核", profile.persona.clone(), 3),
            FieldSpec::multi("話し方", profile.speech.clone(), 2),
            FieldSpec::multi("性格の側面（改行区切り）", profile.facets.join("\n"), 3),
            FieldSpec::multi("会話例（改行区切り）", profile.examples.join("\n"), 3),
            FieldSpec::multi("背景（改行区切り）", profile.background.join("\n"), 3),
            FieldSpec::multi("表現語彙（改行区切り）", profile.expressions.join("\n"), 2),
            FieldSpec::line("VRM パス", character.avatar.clone()),
            FieldSpec::line("声のプリセット", character.voice.clone()),
        ];
        self.character = character;
        self.open(Form::Character, fields, window, cx);
    }
}

pub(super) fn section(label: &'static str, action: impl IntoElement) -> impl IntoElement {
    let theme = Theme::strawberry_milk();
    div()
        .flex()
        .items_center()
        .justify_between()
        .text_color(theme.ink)
        .mb(px(4.0))
        .child(
            div()
                .text_base()
                .font_weight(gpui::FontWeight::BOLD)
                .child(label),
        )
        .child(action)
}

pub(super) fn action(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    action: Action,
    cx: &Context<Window>,
) -> Button {
    Button::new(id)
        .label(label)
        .on_click(cx.listener(move |window, _, _, cx| window.apply_settings(action.clone(), cx)))
}
