//! `設定 — ene`: the four-chapter settings studio.
//!
//! The window owns one [`Settings`] value: the host configuration it mirrors,
//! the open editor form (anchored to the row it belongs to), the single shared
//! dropdown state and the chapter it is showing.

mod action_menu;
mod administration;
mod chapters;
mod character_form;
mod character_template;
mod characters;
mod companions;
mod connection_row;
mod connections;
mod credentials;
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
pub(crate) use connections::ConnectionPage;
use connections::is_mcp;
pub(crate) use fields::ProviderInputs;
pub(in crate::settings) use fields::{FieldInput, FieldSpec};
use fields::{line_input, multiline_input};
use gpui::base::StyledExt;
pub(in crate::settings) use roles::ROLES;
pub(crate) use widgets::labeled_field;

use crate::{
    network::{Action, mutation},
    ui::{
        dropdown::{Choice, Picker},
        icons::Icon,
        theme::Theme,
        widgets::Tone,
    },
    window::{Confirmation, Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::component::input::{Input, InputState, TextareaState};
use gpui::component::scroll::ScrollableElement as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Subscription, Window as GpuiWindow, div, px,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const REMOTE_ENDPOINT: &str = "https://ene.example.com/rpc";
const REMOTE_TOKEN: &str = "Owner Bearer トークン";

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

/// The editor that owns the studio, together with the row it was opened for.
///
/// Keeping the two together is what lets a caller ask "is this the key form for
/// *this* connection?" without comparing a form tag and a target string that
/// could drift apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ActiveEditor {
    /// A row the host does not have yet, so there is nothing to name.
    Creating(Form),
    /// The saved row `target`.
    Editing { form: Form, target: String },
}

impl ActiveEditor {
    fn new(form: Form, target: String) -> Self {
        if target.is_empty() {
            Self::Creating(form)
        } else {
            Self::Editing { form, target }
        }
    }

    /// The kind of row this editor writes.
    fn form(&self) -> Form {
        match self {
            Self::Creating(form) | Self::Editing { form, .. } => *form,
        }
    }

    /// The saved row this editor writes, empty while it is still creating one.
    fn target(&self) -> &str {
        match self {
            Self::Creating(_) => "",
            Self::Editing { target, .. } => target,
        }
    }
}

/// Collapsible panels that are not full editor forms.
#[derive(Clone, Copy, Default)]
pub(super) struct Panels {
    detail: Option<forms::Detail>,
    pub(super) capabilities: bool,
    pub(super) remote_host: bool,
    pub(super) add_mcp: bool,
}

/// What one studio render borrows from the window, bundled to keep the entry
/// point inside the argument limit.
#[derive(Clone, Copy)]
pub(crate) struct Studio<'a> {
    pub(crate) companion_id: &'a str,
    pub(crate) local: &'a crate::Local,
    pub(crate) watch_available: bool,
    pub(crate) managed: bool,
    pub(crate) pod_visible: bool,
    pub(crate) connected: bool,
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
    pub(crate) presets: Vec<w::ProviderPreset>,
    pub(crate) models: BTreeMap<(String, i32), Vec<String>>,
    pub(crate) mcp_tools: Vec<String>,
    pub(crate) preview_reply: String,
    pub(crate) preview_row: Option<String>,
    pub(crate) audit: Vec<w::AuditEntry>,
    /// The saved remote HTTPS endpoint, when one is configured.
    pub(crate) remote_current: Option<String>,
    pub(crate) voice: voice::VoiceTest,
    pub(super) panels: Panels,
    pub(super) chapter: Chapter,
    connection_page: ConnectionPage,
    expanded_connection: Option<String>,
    provider_advanced: bool,
    pub(crate) pending_connection_write: Option<String>,
    pub(super) editor: Option<ActiveEditor>,
    pub(super) form_error: Option<&'static str>,
    pub(in crate::settings) fields: Vec<(&'static str, FieldInput)>,
    /// Watchers that redraw the studio when a form input changes.
    ///
    /// The inputs are entities of their own, so without these the open body
    /// would keep whatever it derived from their values when the form opened.
    _field_watchers: Vec<Subscription>,
    /// Whether saving the key also applies it to every other Sakura connection.
    pub(super) credential_bulk: bool,
    /// Whether the Google Agent Platform block shows the raw JSON editor.
    pub(super) schema_raw: bool,
    pub(super) preview_pending: Option<uuid::Uuid>,
    pub(super) connection: w::Connection,
    pub(super) character: w::Character,
    pub(super) companion: w::Companion,
    pub(super) provider: w::ProviderKind,
    pub(super) all_mcp_tools: bool,
    pub(super) role: Role,
    pub(super) rule_allow: bool,
    pub(super) export_profile: bool,
    pub(super) export_avatar: bool,
    pub(super) export_voice: bool,
    pub(super) remote_endpoint: Entity<InputState>,
    pub(super) remote_token: Entity<InputState>,
    pub(in crate::settings) mcp: mcp_wizard::McpWizard,
    pub(in crate::settings) search: web_search_card::SearchCard,
}

impl Settings {
    pub(crate) fn replace_data(&mut self, settings: w::Settings) {
        self.models.retain(|(id, _), _| {
            let old = self.data.connections.iter().find(|c| &c.id == id);
            let new = settings.connections.iter().find(|c| &c.id == id);
            old.zip(new).is_some_and(|(a, b)| a.revision == b.revision)
        });
        self.data = settings;
    }

    pub(crate) fn receive_models(
        &mut self,
        id: String,
        revision: i64,
        role: w::model_selection::Role,
        ids: Vec<String>,
    ) {
        if revision == 0
            || self
                .data
                .connections
                .iter()
                .any(|c| c.id == id && c.revision == revision)
        {
            self.models.insert((id, role as i32), ids);
        }
    }

    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            data: w::Settings::default(),
            presets: Vec::new(),
            models: BTreeMap::new(),
            mcp_tools: Vec::new(),
            preview_reply: String::new(),
            preview_row: None,
            audit: Vec::new(),
            remote_current: None,
            voice: voice::VoiceTest::new(window, cx),
            panels: Panels::default(),
            chapter: Chapter::default(),
            connection_page: ConnectionPage::default(),
            expanded_connection: None,
            provider_advanced: false,
            pending_connection_write: None,
            editor: None,
            form_error: None,
            fields: Vec::new(),
            _field_watchers: Vec::new(),
            credential_bulk: false,
            schema_raw: false,
            preview_pending: None,
            connection: w::Connection::default(),
            character: w::Character::default(),
            companion: w::Companion::default(),
            provider: w::ProviderKind::OpenaiCompatible,
            all_mcp_tools: false,
            role: Role::Dialogue,
            rule_allow: true,
            export_profile: true,
            export_avatar: true,
            export_voice: true,
            remote_endpoint: line_input(window, cx, REMOTE_ENDPOINT, "", false),
            remote_token: line_input(window, cx, REMOTE_TOKEN, "", true),
            mcp: mcp_wizard::McpWizard::new(window, cx),
            search: web_search_card::SearchCard::new(window, cx),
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
        self.mcp.rebind(window, cx);
        self.search.rebind(window, cx);
        self.close_form();
        self.remote_current = crate::network::remote_endpoint(config);
        self.rebind_remote(window, cx);
        let active = web_search_card::active(&self.data.connections).cloned();
        self.search.sync(active.as_ref(), window, cx);
    }

    /// Rebuilds the two remote-host inputs for the window that will draw them.
    fn rebind_remote(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.remote_endpoint = line_input(
            window,
            cx,
            REMOTE_ENDPOINT,
            self.remote_current.clone().unwrap_or_default(),
            false,
        );
        self.remote_token = line_input(window, cx, REMOTE_TOKEN, "", true);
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

    pub(super) fn probe_result(
        &self,
        connection: &w::Connection,
    ) -> Option<w::probe_result::Status> {
        self.data
            .last_checks
            .iter()
            .find(|probe| {
                probe.connection_id == connection.id
                    && probe.connection_revision == connection.revision
            })?
            .status
            .as_known()
    }

    pub(crate) fn offers(&self, connection: &w::Connection, role: Role) -> bool {
        role_editor::available(&self.presets, &self.data.plugins, connection, role)
    }

    /// Whether a connection serves speech, so its model list is a speaker list.
    pub(crate) fn is_voice_connection(&self, id: &str) -> bool {
        self.data
            .connections
            .iter()
            .find(|connection| connection.id == id)
            .is_some_and(|connection| {
                connection.kind == w::ProviderKind::Voicevox || connection.plugin_id == "voicevox"
            })
    }

    pub(crate) fn show_connections(&mut self, page: ConnectionPage) {
        self.set_chapter(Chapter::Connections);
        self.connection_page = page;
    }

    pub(crate) fn set_chapter(&mut self, chapter: Chapter) {
        self.chapter = chapter;
        self.expanded_connection = None;
        self.close_form();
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
        self.clear_editor_results();
        self.provider_advanced = false;
        self.panels.detail = None;
        self.editor = Some(ActiveEditor::new(form, target));
        self.form_error = None;
        self.fields = specs
            .into_iter()
            .map(|spec| {
                let input = if spec.rows > 1 {
                    FieldInput::Multi(multiline_input(
                        window, cx, spec.label, spec.value, spec.rows,
                    ))
                } else {
                    FieldInput::Line(line_input(window, cx, spec.label, spec.value, spec.masked))
                };
                (spec.label, input)
            })
            .collect();
        self._field_watchers = fields::watch(&self.fields, cx);
    }

    pub(crate) fn finish_connection_write(&mut self, key: &str, saved_id: Option<String>) {
        if self.pending_connection_write.as_deref() != Some(key) {
            return;
        }
        self.pending_connection_write = None;
        if let Some(id) = saved_id {
            self.close_form();
            self.panels.add_mcp = false;
            self.expanded_connection = Some(id);
        }
    }

    pub(super) fn close_form(&mut self) {
        self.clear_editor_results();
        self.pending_connection_write = None;
        self.editor = None;
        self.form_error = None;
        self.fields.clear();
        self._field_watchers.clear();
        self.credential_bulk = false;
        self.schema_raw = false;
    }

    pub(crate) fn disconnect(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.data = w::Settings::default();
        self.presets.clear();
        self.search.disconnected(window, cx);
        self.close_form();
        self.expanded_connection = None;
        self.panels.add_mcp = false;
    }

    pub(crate) fn clear_editor_results(&mut self) {
        self.mcp_tools.clear();
        self.preview_reply.clear();
        self.preview_row = None;
        self.preview_pending = None;
    }

    /// The kind of editor the studio is showing, if any.
    pub(super) fn open_form(&self) -> Option<Form> {
        self.editor.as_ref().map(ActiveEditor::form)
    }

    /// True when the open form edits the row `target` of the given kind.
    pub(super) fn editing(&self, form: Form, target: &str) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|active| active.form() == form && active.target() == target)
    }

    /// True when the open form creates a new item of this kind.
    pub(super) fn creating(&self, form: Form) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|active| active.form() == form && active.target().is_empty())
    }

    /// Speaker identifiers offered by the voice picker.
    pub(in crate::settings) fn speaker_choices(&self) -> Vec<Choice> {
        self.models
            .iter()
            .filter(|((_, role), _)| *role == Role::Synthesis as i32)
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
        self.model_ids(connection, self.role)
            .iter()
            .cloned()
            .map(Choice::plain)
            .collect()
    }

    pub(crate) fn model_ids(&self, connection: &str, role: Role) -> &[String] {
        self.models
            .get(&(connection.to_owned(), role as i32))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn render(
        &self,
        cx: &mut Context<Window>,
        voice: &crate::sound::VoiceDiagnostics,
        snapshot: &w::Snapshot,
        studio: Studio<'_>,
    ) -> impl IntoElement {
        let theme = Theme::strawberry_milk();
        let switcher = cx.entity();
        let sidebar = widgets::sidebar(self.chapter, &theme, move |chapter| {
            let switcher = switcher.clone();
            Box::new(move |_, cx| {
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
            Chapter::Connections => connections::render(self, snapshot, studio, cx),
            Chapter::Voice => self.voice.render(self, voice, cx).into_any_element(),
            Chapter::Device => {
                administration::device_chapter(self, snapshot, studio, cx).into_any_element()
            }
        };
        div()
            .size_full()
            .v_flex()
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
                            .v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .when(self.chapter == Chapter::Connections, |pane| {
                                pane.child(connections::navigation(self, &theme, cx))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .px(px(24.))
                                    .py(px(18.))
                                    .child(body)
                                    .overflow_y_scrollbar()
                                    .id(gpui::SharedString::from(format!(
                                        "settings-{}-{:?}",
                                        self.chapter.key(),
                                        self.connection_page
                                    ))),
                            ),
                    ),
            )
    }
}
