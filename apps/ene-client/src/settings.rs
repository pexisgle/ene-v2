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
mod local_models;
mod plugins_section;
mod policy;
mod provider_form;
mod remote;
mod role_editor;
mod roles;
mod save;
mod setup;
mod voice;
mod web_search_card;
mod widgets;

pub(crate) use chapters::Chapter;
pub(crate) use connections::ConnectionPage;
use connections::is_mcp;
use fields::ProviderInputs;
pub(in crate::settings) use fields::{FieldInput, FieldSpec};
use fields::{line_input, multiline_input};
use gpui::base::StyledExt;
pub(in crate::settings) use roles::ROLES;
pub(crate) use setup::SetupStep;

use crate::{
    network::Action,
    ui::{
        dropdown::{Choice, Picker},
        icons::Icon,
        theme::Theme,
        widgets::Tone,
    },
    window::{Confirmation, Window, value},
};
use ene_rpc::{self as w, model_selection::Role};
use gpui::component::input::{Input, InputState};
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

/// Collapsible panels that are not full editor forms.
#[derive(Clone, Copy, Default)]
pub(super) struct Panels {
    detail: Option<forms::Detail>,
    pub(super) capabilities: bool,
    pub(super) remote_host: bool,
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

/// The models one connection listed for one role, with the effort levels each
/// one offers.
#[derive(Clone, Debug, Default)]
pub(crate) struct ListedModels {
    pub(crate) ids: Vec<String>,
    reasoning: BTreeMap<String, Vec<w::ReasoningEffort>>,
}

impl ListedModels {
    /// The list the host answered.
    fn host(list: w::ModelList) -> Self {
        let w::ModelList { ids, reasoning, .. } = list;
        Self {
            ids,
            reasoning: reasoning
                .into_iter()
                .filter(|entry| !entry.id.is_empty())
                .map(|entry| {
                    let levels = entry
                        .levels
                        .into_iter()
                        .filter_map(|level| level.as_known())
                        .collect();
                    (entry.id, levels)
                })
                .collect(),
        }
    }

    /// The effort levels `model` offers; empty when the host named none.
    pub(crate) fn levels(&self, model: &str) -> &[w::ReasoningEffort] {
        self.reasoning.get(model).map_or(&[], Vec::as_slice)
    }
}

pub(crate) struct Settings {
    pub(crate) data: w::Settings,
    pub(crate) presets: Vec<w::ProviderPreset>,
    pub(crate) models: BTreeMap<(String, i32), ListedModels>,
    pub(crate) mcp_tools: Vec<String>,
    pub(crate) preview_reply: String,
    pub(crate) preview_row: Option<String>,
    /// The saved remote HTTPS endpoint, when one is configured.
    pub(crate) remote_current: Option<String>,
    pub(crate) voice: voice::VoiceTest,
    pub(super) panels: Panels,
    pub(super) chapter: Chapter,
    connection_page: ConnectionPage,
    expanded_connection: Option<String>,
    provider_advanced: bool,
    pub(crate) pending_connection_write: Option<String>,
    /// The open form and the saved row it edits, empty while creating one.
    pub(super) editor: Option<(Form, String)>,
    pub(super) form_error: Option<&'static str>,
    pub(in crate::settings) fields: Vec<(&'static str, FieldInput)>,
    /// Watchers that redraw the studio when a form input changes.
    ///
    /// The inputs are entities of their own, so without these the open body
    /// would keep whatever it derived from their values when the form opened.
    _field_watchers: Vec<Subscription>,
    pub(super) preview_pending: Option<uuid::Uuid>,
    pub(super) connection: w::Connection,
    pub(super) character: w::Character,
    pub(super) companion: w::Companion,
    pub(super) role: Role,
    /// The reasoning effort the open role editor saves with the assignment.
    pub(super) reasoning_effort: w::ReasoningEffort,
    pub(super) rule_effect: w::RuleEffect,
    pub(super) export_profile: bool,
    pub(super) export_avatar: bool,
    pub(super) export_voice: bool,
    pub(super) remote_endpoint: Entity<InputState>,
    pub(super) remote_token: Entity<InputState>,
    pub(in crate::settings) search: web_search_card::SearchCard,
    /// The host's local runtime as last read; `None` until the page asks.
    pub(crate) local_runtime: Option<w::LocalRuntime>,
    /// The roles the local setup will run.
    pub(in crate::settings) local_roles: Vec<Role>,
    /// Models the user picked instead of the recommendation, by role.
    pub(in crate::settings) local_choices: BTreeMap<i32, String>,
    /// The llama.cpp build the user picked instead of the recommendation.
    pub(in crate::settings) local_backend: Option<String>,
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
        role: w::model_selection::Role,
        list: w::ModelList,
    ) {
        if list.connection_revision == 0
            || self
                .data
                .connections
                .iter()
                .any(|c| c.id == id && c.revision == list.connection_revision)
        {
            self.models
                .insert((id, role as i32), ListedModels::host(list));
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
            preview_pending: None,
            connection: w::Connection::default(),
            character: w::Character::default(),
            companion: w::Companion::default(),
            role: Role::Dialogue,
            reasoning_effort: w::ReasoningEffort::Unspecified,
            rule_effect: w::RuleEffect::Allow,
            export_profile: true,
            export_avatar: true,
            export_voice: true,
            remote_endpoint: line_input(window, cx, REMOTE_ENDPOINT, "", false),
            remote_token: line_input(window, cx, REMOTE_TOKEN, "", true),
            search: web_search_card::SearchCard::new(window, cx),
            local_runtime: None,
            local_roles: local_models::default_roles(),
            local_choices: BTreeMap::new(),
            local_backend: None,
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
        self.editor = Some((form, target));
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
    }

    pub(crate) fn disconnect(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.data = w::Settings::default();
        self.presets.clear();
        self.local_runtime = None;
        self.search.disconnected(window, cx);
        self.close_form();
        self.expanded_connection = None;
    }

    pub(crate) fn clear_editor_results(&mut self) {
        self.mcp_tools.clear();
        self.preview_reply.clear();
        self.preview_row = None;
        self.preview_pending = None;
    }

    /// The kind of editor the studio is showing, if any.
    pub(super) fn open_form(&self) -> Option<Form> {
        self.editor.as_ref().map(|(form, _)| *form)
    }

    /// True when the open form edits the row `target` of the given kind.
    pub(super) fn editing(&self, form: Form, target: &str) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|(open, row)| *open == form && row == target)
    }

    /// True when the open form creates a new item of this kind.
    pub(super) fn creating(&self, form: Form) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|(open, row)| *open == form && row.is_empty())
    }

    /// Speaker identifiers offered by the voice picker.
    pub(in crate::settings) fn speaker_choices(&self) -> Vec<Choice> {
        self.models
            .iter()
            .filter(|((_, role), _)| *role == Role::Synthesis as i32)
            .flat_map(|(_, listed)| &listed.ids)
            .cloned()
            .map(Choice::speaker)
            .collect()
    }

    /// The ids a connection listed for the role being edited.
    pub(in crate::settings) fn models_for(&self, connection: &str) -> Vec<Choice> {
        self.models
            .get(&(connection.to_owned(), self.role as i32))
            .map(|listed| &listed.ids)
            .into_iter()
            .flatten()
            .cloned()
            .map(Choice::plain)
            .collect()
    }

    /// The effort levels the model named in the open form offers, empty when
    /// the role's calls carry no effort or the model offers none.
    pub(in crate::settings) fn effort_levels(&self, cx: &App) -> &[w::ReasoningEffort] {
        if !role_editor::takes_effort(self.role) {
            return &[];
        }
        let model = self
            .fields
            .first()
            .map_or_else(String::new, |(_, field)| field.text(cx));
        self.models
            .get(&(self.connection.id.clone(), self.role as i32))
            .map_or(&[], |listed| listed.levels(&model))
    }

    /// Keeps the open form's effort only while the chosen model offers it.
    pub(in crate::settings) fn sync_effort(&mut self, cx: &App) {
        let levels = self.effort_levels(cx).to_vec();
        self.reasoning_effort =
            role_editor::effort_after_model_change(self.role, self.reasoning_effort, &levels);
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
            Chapter::Device => {
                administration::device_chapter(self, voice, snapshot, studio, cx).into_any_element()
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
