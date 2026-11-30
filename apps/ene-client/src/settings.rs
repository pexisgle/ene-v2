//! `設定 — ene`: the four-chapter settings studio.
//!
//! The window owns one [`Settings`] value: the host configuration it mirrors,
//! the open editor form (anchored to the row it belongs to), the single shared
//! dropdown state and the chapter it is showing.

mod administration;
mod chapters;
mod character_form;
mod character_template;
mod characters;
mod companions;
mod connection_row;
mod connections;
mod credentials;
mod dropdown;
mod fields;
mod forms;
mod mcp_wizard;
mod plugins_section;
mod policy;
mod provider_form;
mod remote;
mod role_editor;
mod roles;
mod save;
mod schema_options;
mod voice;
mod web_search_card;
mod widgets;

pub(crate) use chapters::Chapter;
use connections::is_mcp;
use dropdown::{Choice, PickerSpec, PickerState};
pub(in crate::settings) use fields::{FieldInput, FieldSpec};
pub(in crate::settings) use roles::{ROLES, role_icon};

use crate::{
    network::{Action, mutation},
    ui::{icons::Icon, theme::Theme, widgets::Tone},
    window::{Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::component::input::{Input, InputState, TextareaState};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window as GpuiWindow, div,
    px,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Which editor form is open; the target row decides where it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Collapsible panels that are not full editor forms.
#[derive(Clone, Copy, Default)]
pub(super) struct Panels {
    pub(super) create_companion: bool,
    pub(super) remote_host: bool,
    pub(super) add_mcp: bool,
}

/// What one studio render borrows from the window, bundled to keep the entry
/// point inside the argument limit.
#[derive(Clone, Copy)]
pub(crate) struct Studio<'a> {
    pub(crate) companion_id: &'a str,
    pub(crate) local: &'a crate::Local,
    pub(crate) managed: bool,
    pub(crate) pod_visible: bool,
}

impl Studio<'_> {
    /// Whether this device is the one currently holding the conversation.
    pub(crate) fn active(self, snapshot: &w::Snapshot) -> bool {
        snapshot.activations.iter().any(|entry| {
            entry.companion_id == self.companion_id && entry.device_id == self.local.id
        })
    }
}

pub(crate) struct Settings {
    pub(crate) data: w::Settings,
    pub(crate) models: BTreeMap<String, Vec<String>>,
    pub(crate) mcp_tools: Vec<String>,
    pub(crate) preview_reply: String,
    pub(crate) audit: Vec<w::AuditEntry>,
    /// The saved remote HTTPS endpoint, when one is configured.
    pub(crate) remote_current: Option<String>,
    /// Per-connection probe outcome for the badge in `接続`.
    pub(crate) probe: BTreeMap<String, Result<(), String>>,
    pub(crate) voice: voice::VoiceTest,
    pub(super) panels: Panels,
    pub(super) chapter: Chapter,
    pub(super) form: Option<Form>,
    pub(super) form_error: Option<&'static str>,
    pub(super) target: String,
    pub(in crate::settings) fields: Vec<(&'static str, FieldInput)>,
    pub(super) delete_armed: Option<String>,
    /// The connection whose stored key is armed for deletion.
    pub(super) credential_armed: Option<String>,
    /// Whether saving the key also applies it to every other Sakura connection.
    pub(super) credential_bulk: bool,
    /// Whether the Google Agent Platform block shows the raw JSON editor.
    pub(super) schema_raw: bool,
    pub(super) preview_pending: bool,
    pub(super) connection: w::Connection,
    pub(super) character: w::Character,
    pub(super) companion: w::Companion,
    pub(super) provider: w::ProviderKind,
    pub(super) all_mcp_tools: bool,
    pub(super) role: Role,
    pub(crate) full_access_confirmation: Option<i64>,
    pub(super) rule_allow: bool,
    pub(super) export_profile: bool,
    pub(super) export_avatar: bool,
    pub(super) export_voice: bool,
    pub(super) remote_endpoint: Entity<InputState>,
    pub(super) remote_token: Entity<InputState>,
    pub(in crate::settings) mcp: mcp_wizard::McpWizard,
    pub(in crate::settings) search: web_search_card::SearchCard,
    picker: PickerState,
    picker_key: Option<String>,
}

impl Settings {
    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            data: w::Settings::default(),
            models: BTreeMap::new(),
            mcp_tools: Vec::new(),
            preview_reply: String::new(),
            audit: Vec::new(),
            remote_current: None,
            probe: BTreeMap::new(),
            voice: voice::VoiceTest::new(window, cx),
            panels: Panels::default(),
            chapter: Chapter::default(),
            form: None,
            form_error: None,
            target: String::new(),
            fields: Vec::new(),
            delete_armed: None,
            credential_armed: None,
            credential_bulk: false,
            schema_raw: false,
            preview_pending: false,
            connection: w::Connection::default(),
            character: w::Character::default(),
            companion: w::Companion::default(),
            provider: w::ProviderKind::OpenaiCompatible,
            all_mcp_tools: false,
            role: Role::Dialogue,
            full_access_confirmation: None,
            rule_allow: true,
            export_profile: true,
            export_avatar: true,
            export_voice: true,
            remote_endpoint: cx
                .new(|cx| InputState::new(window, cx).placeholder("https://ene.example.com/rpc")),
            remote_token: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Owner Bearer トークン")
                    .masked(true)
            }),
            mcp: mcp_wizard::McpWizard::new(window, cx),
            search: web_search_card::SearchCard::new(window, cx),
            picker: PickerState::new(window, cx, "絞り込み…"),
            picker_key: None,
        }
    }

    /// Rebinds every input to the settings window so typing and focus land in
    /// the studio rather than the pod.
    pub(crate) fn bind_window(
        &mut self,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
        config: &Path,
    ) {
        self.voice.rebind(window, cx);
        self.picker.rebind(window, cx);
        self.mcp.rebind(window, cx);
        self.search.rebind(window, cx);
        self.form = None;
        self.target.clear();
        self.fields.clear();
        self.picker_key = None;
        self.remote_endpoint =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://ene.example.com/rpc"));
        self.remote_token = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Owner Bearer トークン")
                .masked(true)
        });
        self.remote_current = remote::read_host(config);
        if let Some(endpoint) = self.remote_current.clone() {
            self.remote_endpoint
                .update(cx, |input, cx| input.set_value(endpoint, window, cx));
        }
        let active = web_search_card::active(&self.data.connections).cloned();
        self.search.sync(active.as_ref(), window, cx);
    }

    pub(crate) fn remote_inputs(&self) -> [Entity<InputState>; 2] {
        [self.remote_endpoint.clone(), self.remote_token.clone()]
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

    /// Shows or hides the API key the open credential form carries.
    pub(super) fn set_credential_masked(
        &self,
        masked: bool,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if let Some((_, input)) = self.fields.first() {
            input.set_masked(masked, window, cx);
        }
    }

    pub(crate) fn record_probe(&mut self, connection: String, result: Result<(), String>) {
        self.probe.insert(connection, result);
    }

    /// The last probe outcome for a connection, `None` while unchecked.
    pub(super) fn probe_result(&self, connection: &str) -> Option<&Result<(), String>> {
        self.probe.get(connection)
    }

    /// Whether a connection serves speech, so its model list is a speaker list.
    pub(crate) fn is_voice_connection(&self, id: &str) -> bool {
        self.data
            .connections
            .iter()
            .find(|connection| connection.id == id)
            .is_some_and(|connection| connection.kind == w::ProviderKind::Voicevox)
    }

    pub(crate) fn set_chapter(&mut self, chapter: Chapter) {
        self.chapter = chapter;
        self.form = None;
        self.target.clear();
        self.fields.clear();
        self.picker_key = None;
        self.delete_armed = None;
        self.credential_armed = None;
        self.credential_bulk = false;
        self.schema_raw = false;
        self.preview_pending = false;
        self.full_access_confirmation = None;
        self.panels = Panels::default();
    }

    pub(in crate::settings) fn open(
        &mut self,
        form: Form,
        target: String,
        specs: impl IntoIterator<Item = FieldSpec>,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.form = Some(form);
        self.form_error = None;
        self.target = target;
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

    pub(super) fn close_form(&mut self) {
        self.form = None;
        self.form_error = None;
        self.target.clear();
        self.fields.clear();
        self.picker_key = None;
        self.credential_bulk = false;
        self.schema_raw = false;
    }

    /// True when the open form edits the row `target` of the given kind.
    pub(super) fn editing(&self, form: Form, target: &str) -> bool {
        self.form == Some(form) && self.target == target
    }

    /// True when the open form creates a new item of this kind.
    pub(super) fn creating(&self, form: Form) -> bool {
        self.form == Some(form) && self.target.is_empty()
    }

    pub(super) fn picker_open(&self, key: &str) -> bool {
        self.picker_key.as_deref() == Some(key)
    }

    pub(super) fn toggle_picker(
        &mut self,
        key: &str,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if self.picker_open(key) {
            self.picker_key = None;
        } else {
            self.picker.clear(window, cx);
            self.picker_key = Some(key.to_owned());
        }
    }

    pub(super) fn picker_query(&self, cx: &App) -> String {
        if self.picker_key.is_some() {
            self.picker.query(cx)
        } else {
            String::new()
        }
    }

    pub(in crate::settings) fn picker_state(&self) -> &PickerState {
        &self.picker
    }

    pub(super) fn close_picker(&mut self) {
        self.picker_key = None;
    }

    /// Speaker identifiers offered by the voice picker.
    pub(in crate::settings) fn speaker_choices(&self) -> Vec<Choice> {
        self.models
            .iter()
            .filter(|(id, _)| self.is_voice_connection(id))
            .flat_map(|(_, ids)| ids)
            .cloned()
            .map(|speaker| {
                let detail = speaker
                    .split_once(':')
                    .map_or_else(|| speaker.clone(), |(id, _)| format!("ID: {id}"));
                Choice {
                    value: speaker.clone(),
                    label: speaker,
                    detail: Some(detail),
                }
            })
            .collect()
    }

    /// Models offered by a connection, or its speakers when it is a voice one.
    pub(in crate::settings) fn models_for(&self, connection: &str) -> Vec<Choice> {
        self.model_ids(connection)
            .iter()
            .cloned()
            .map(Choice::plain)
            .collect()
    }

    pub(crate) fn model_ids(&self, connection: &str) -> &[String] {
        self.models.get(connection).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn render(
        &self,
        cx: &mut Context<Window>,
        voice: &crate::sound::VoiceDiagnostics,
        snapshot: &w::Snapshot,
        studio: Studio<'_>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let items: Vec<widgets::ChapterItem> = Chapter::ALL
            .into_iter()
            .map(|chapter| widgets::ChapterItem {
                id: chapter.key(),
                label: chapter.label(),
                icon: chapter.icon(),
            })
            .collect();
        let switcher = cx.entity();
        let sidebar = widgets::sidebar(&items, self.chapter.key(), &theme, move |key| {
            let switcher = switcher.clone();
            Box::new(move |_, cx| {
                let chapter = Chapter::from_key(key);
                switcher.update(cx, |window, cx| {
                    window.switch_chapter(chapter);
                    cx.notify();
                });
            })
        });
        let body = match self.chapter {
            Chapter::Companions => {
                companions::render(self, snapshot, studio.companion_id, cx).into_any_element()
            }
            Chapter::Connections => {
                connections::render(self, snapshot, studio.companion_id, cx).into_any_element()
            }
            Chapter::Voice => self.voice.render(self, voice, cx).into_any_element(),
            Chapter::Device => {
                administration::device_chapter(self, snapshot, studio, cx).into_any_element()
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.bg_surface)
            .text_color(theme.ink)
            .child(widgets::titlebar(&theme))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(sidebar)
                    .child(
                        div()
                            .id("settings-body")
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(28.))
                            .py(px(22.))
                            .child(body),
                    ),
            )
    }
}
