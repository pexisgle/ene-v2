//! `設定 — ene`: the four-chapter settings studio.
//!
//! The window owns one [`Settings`] value: the host configuration it mirrors,
//! the open editor form (anchored to the row it belongs to), the single shared
//! dropdown state and the chapter it is showing.

mod action_menu;
mod administration;
mod chapters;
mod character_template;
mod characters;
mod companion_form;
mod companions;
mod connection_row;
mod connections;
mod credentials;
mod declared;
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
mod widgets;

pub(crate) use chapters::Chapter;
pub(crate) use connections::ConnectionPage;
use connections::is_mcp;
pub(in crate::settings) use fields::{FieldInput, FieldSpec};
use fields::{line_input, multiline_input};
use gpui::base::StyledExt;
pub(crate) use policy::rule_label;
pub(crate) use provider_form::local_connection;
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
    SharedString, Styled as _, Subscription, Window as GpuiWindow, div, px,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const REMOTE_ENDPOINT: &str = "https://ene.example.com/rpc";
const REMOTE_TOKEN: &str = "Owner Bearer トークン";

/// Which editor form is open; the target row decides where it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    Provider,
    Companion,
    Credential,
    Role,
    Policy,
    Rule,
    Plugin,
    ClientPlugin,
    PluginSettings,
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

/// The models one connection listed for one role.
pub(crate) type ListedModels = Vec<w::ModelInfo>;

pub(crate) struct Settings {
    pub(crate) data: w::Settings,
    pub(crate) presets: Vec<w::ProviderPreset>,
    pub(crate) models: BTreeMap<(String, i32), ListedModels>,
    /// The voices the companion's speech model speaks in.
    pub(crate) voices: w::VoiceCatalog,
    pub(crate) mcp_tools: Vec<String>,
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
    pub(in crate::settings) fields: Vec<(SharedString, FieldInput)>,
    /// Watchers that redraw the studio when a form input changes.
    ///
    /// The inputs are entities of their own, so without these the open body
    /// would keep whatever it derived from their values when the form opened.
    _field_watchers: Vec<Subscription>,
    /// The saved secrets the open plugin form deletes when it is saved, by key.
    pub(super) plugin_cleared: BTreeSet<String>,
    pub(super) connection: w::Connection,
    pub(super) companion: w::Companion,
    pub(super) role: Role,
    pub(super) rule_effect: w::RuleEffect,
    pub(super) export_profile: bool,
    pub(super) export_avatar: bool,
    pub(super) export_voice: bool,
    pub(super) remote_endpoint: Entity<InputState>,
    pub(super) remote_token: Entity<InputState>,
}

impl Settings {
    pub(crate) fn replace_data(&mut self, settings: w::Settings) {
        self.models.retain(|(id, _), _| {
            let old = self.data.connections.iter().find(|c| &c.id == id);
            let new = settings.connections.iter().find(|c| &c.id == id);
            old.zip(new).is_some_and(|(a, b)| a.revision == b.revision)
        });
        // A plugin form compares its fields with the saved settings by position,
        // so it closes when the answer changes them.
        if let Some((Form::PluginSettings, id)) = &self.editor {
            let saved = |plugins: &[w::Plugin]| {
                let plugin = plugins.iter().find(|plugin| &plugin.id == id);
                plugin.map(|plugin| plugin.settings.clone())
            };
            if saved(&self.data.plugins) != saved(&settings.plugins) {
                self.close_form();
            }
        }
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
            self.models.insert((id, role as i32), list.models);
        }
    }

    pub(crate) fn new(window: &mut GpuiWindow, cx: &mut Context<Window>) -> Self {
        Self {
            data: w::Settings::default(),
            presets: Vec::new(),
            models: BTreeMap::new(),
            voices: w::VoiceCatalog::default(),
            mcp_tools: Vec::new(),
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
            plugin_cleared: BTreeSet::new(),
            connection: w::Connection::default(),
            companion: w::Companion::default(),
            role: Role::Dialogue,
            rule_effect: w::RuleEffect::Allow,
            export_profile: true,
            export_avatar: true,
            export_voice: true,
            remote_endpoint: line_input(window, cx, REMOTE_ENDPOINT.into(), "", false),
            remote_token: line_input(window, cx, REMOTE_TOKEN.into(), "", true),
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
        self.close_form();
        self.remote_current = crate::network::remote_endpoint(config);
        self.rebind_remote(window, cx);
    }

    /// Rebuilds the two remote-host inputs for the window that will draw them.
    fn rebind_remote(&mut self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.remote_endpoint = line_input(
            window,
            cx,
            REMOTE_ENDPOINT.into(),
            self.remote_current.clone().unwrap_or_default(),
            false,
        );
        self.remote_token = line_input(window, cx, REMOTE_TOKEN.into(), "", true);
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
        role_editor::available(&self.presets, connection, role)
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
        self.plugin_cleared.clear();
        self.fields = specs
            .into_iter()
            .map(|spec| {
                let input = if spec.rows > 1 {
                    FieldInput::Multi(multiline_input(
                        window,
                        cx,
                        spec.label.clone(),
                        spec.value,
                        spec.rows,
                    ))
                } else {
                    FieldInput::Line(line_input(
                        window,
                        cx,
                        spec.label.clone(),
                        spec.value,
                        spec.masked,
                    ))
                };
                (spec.label, input)
            })
            .collect();
        self._field_watchers = fields::watch(&self.fields, cx);
    }

    /// The watchers that redraw the studio when an input of the open form
    /// changes, so a body can watch a control of its own too.
    pub(in crate::settings) fn field_watchers(&mut self) -> &mut Vec<Subscription> {
        &mut self._field_watchers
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
        self.plugin_cleared.clear();
    }

    pub(crate) fn disconnect(&mut self) {
        self.data = w::Settings::default();
        self.presets.clear();
        self.close_form();
        self.expanded_connection = None;
    }

    pub(crate) fn clear_editor_results(&mut self) {
        self.mcp_tools.clear();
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

    /// The saved row the open form edits, empty while creating one.
    pub(super) fn target(&self) -> &str {
        self.editor.as_ref().map_or("", |(_, row)| row.as_str())
    }

    /// True when the open form creates a new item of this kind.
    pub(super) fn creating(&self, form: Form) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|(open, row)| *open == form && row.is_empty())
    }

    /// Speaker identifiers offered by the voice picker.
    pub(in crate::settings) fn speaker_choices(&self) -> Vec<Choice> {
        self.voices
            .voices
            .iter()
            .map(|voice| Choice {
                value: voice.id.clone(),
                label: format!("{}（{}）", voice.group, voice.label),
                detail: Some(format!("ID: {}", voice.id)),
            })
            .collect()
    }

    /// The models a connection listed for the role being edited.
    pub(in crate::settings) fn listed(&self, connection: &str) -> &[w::ModelInfo] {
        self.models
            .get(&(connection.to_owned(), self.role as i32))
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
