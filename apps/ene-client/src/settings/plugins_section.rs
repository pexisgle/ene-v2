//! Host and desktop plugin management plus the destructive data reset.
//!
//! Plugins toggle with animated switches; adding one opens a panel above the
//! list so the new row stays where the user clicked. A plugin that declares
//! settings gets a form generated from those declarations; a bundled plugin
//! can only be switched and configured, never replaced or deleted.

use super::*;
use crate::ui::dropdown::Choice;
use crate::ui::widgets::{ButtonStyle, StatusTone};
use gpui::component::IndexPath;
use gpui::component::input::InputEvent;
use gpui::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui::{AppContext as _, IntoElement, RenderOnce};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

pub(super) fn plugins_and_danger(
    settings: &Settings,
    local: &crate::Local,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let add_open = settings.open_form() == Some(Form::Plugin);
    let add_client = settings.creating(Form::ClientPlugin);
    div()
        .w_full()
        .v_flex()
        .gap(px(4.))
        .child(widgets::section_heading(
            "プラグイン管理",
            Some(widgets::action_button(
                "plugin-add",
                if add_open { "閉じる" } else { "追加" },
                {
                    let style = ButtonStyle::new(if add_open { Tone::Soft } else { Tone::Primary });
                    if add_open {
                        style
                    } else {
                        style.icon(Icon::Plus)
                    }
                },
                cx,
                move |window, gpui, cx| {
                    if window.editor().open_form() == Some(Form::Plugin) {
                        window.editor().close_form();
                    } else {
                        let specs = [FieldSpec::line(
                            "マニフェストが入ったフォルダー",
                            String::new(),
                        )];
                        let settings = window.editor();
                        settings.open(Form::Plugin, String::new(), specs, gpui, cx);
                    }
                    cx.notify();
                },
            )),
            theme,
        ))
        .child(
            widgets::card(theme)
                .when(add_open, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, Form::Plugin, cx),
                    ))
                })
                .when(settings.data.plugins.is_empty(), |this| {
                    this.child(
                        div()
                            .px(px(16.))
                            .py(px(14.))
                            .text_xs()
                            .text_color(theme.ink_muted)
                            .child("インストール済みのホストプラグインはありません。"),
                    )
                })
                .children(host_plugins(settings, theme, cx))
                .child(client_plugins_header(local, add_client, theme, cx))
                .when(add_client, |this| {
                    this.child(widgets::expansion_fence(
                        theme,
                        forms::form_body(settings, Form::ClientPlugin, cx),
                    ))
                })
                .children(client_plugins(local, theme, cx)),
        )
        .child(danger_card(theme, cx))
        .into_any_element()
}

fn host_plugins(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    settings
        .data
        .plugins
        .iter()
        .map(|plugin| host_plugin_row(settings, plugin, theme, cx))
        .collect()
}

/// One host plugin row: its summary, its controls and, when open, the form
/// its declared settings generate.
fn host_plugin_row(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let form_open = settings.plugin_forms.is_open(&plugin.id);
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .v_flex()
        .child(
            div()
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .h_flex()
                .justify_between()
                .gap(px(10.))
                .child(host_plugin_summary(plugin, theme))
                .child(host_plugin_controls(settings, plugin, theme, cx)),
        )
        .when(form_open, |this| {
            this.child(settings_form(settings, plugin, theme, cx))
        })
        .into_any_element()
}

/// The name, capabilities, description and problem of one host plugin.
fn host_plugin_summary(plugin: &w::Plugin, theme: &Theme) -> AnyElement {
    let title = if plugin.version.is_empty() {
        plugin.label.clone()
    } else {
        format!("{}  {}", plugin.label, plugin.version)
    };
    div()
        .flex_1()
        .min_w_0()
        .v_flex()
        .gap(px(2.))
        .child(
            div()
                .h_flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .truncate()
                        .child(title),
                )
                .when(plugin.bundled, |this| {
                    this.child(StatusTone::Neutral.pill("組み込み", theme))
                }),
        )
        .when(!plugin.capabilities.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(plugin.capabilities.join(" / ")),
            )
        })
        .when(!plugin.description.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(plugin.description.clone()),
            )
        })
        .when(!plugin.problem.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.amber_fg)
                    .child(plugin.problem.clone()),
            )
        })
        .into_any_element()
}

/// The switch and the actions of one host plugin row.
fn host_plugin_controls(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let id = plugin.id.clone();
    let enabled = plugin.enabled;
    let changed = w::PluginChange {
        id: plugin.id.clone(),
        enabled: Some(!enabled),
        ..Default::default()
    };
    let form_open = settings.plugin_forms.is_open(&id);
    div()
        .flex_none()
        .h_flex()
        .gap(px(8.))
        .child(crate::ui::widgets::toggle_switch(
            format!("plugin-toggle-{id}"),
            enabled,
            true,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                window.apply_settings(Action::PutPlugin(changed.clone()), cx);
            }),
        ))
        .when(!plugin.settings.is_empty(), |this| {
            this.child(settings_button(id.clone(), form_open, cx))
        })
        .when(!plugin.bundled, |this| {
            // A bundled plugin ships with the host: it can be switched and
            // configured, never replaced or deleted.
            this.child(update_button(id.clone(), cx))
                .child(delete_button(id, plugin.label.clone(), cx))
        })
        .into_any_element()
}

/// The button that opens the settings form a plugin declares.
fn settings_button(id: String, open: bool, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        format!("plugin-settings-{id}"),
        if open { "閉じる" } else { "設定" },
        ButtonStyle::new(if open { Tone::Soft } else { Tone::Ghost }).icon(Icon::SlidersVertical),
        cx,
        move |window, gpui, cx| {
            let settings = window.editor();
            let Some(plugin) = settings
                .data
                .plugins
                .iter()
                .find(|plugin| plugin.id == id)
                .cloned()
            else {
                return;
            };
            settings.plugin_forms.toggle(&plugin, gpui, cx);
            cx.notify();
        },
    )
}

/// The button that replaces a plugin with the zip of a newer folder.
fn update_button(id: String, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        format!("plugin-update-{id}"),
        "更新",
        ButtonStyle::new(Tone::Soft),
        cx,
        move |window, gpui, cx| {
            open_update(window, gpui, cx, id.clone());
            cx.notify();
        },
    )
}

/// The button that deletes a plugin, after a confirmation.
fn delete_button(id: String, label: String, cx: &Context<Window>) -> AnyElement {
    widgets::action_button(
        format!("plugin-remove-{id}"),
        "削除",
        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
        cx,
        move |window, gpui, cx| {
            window.confirm_action(
                Confirmation::delete("プラグインを削除しますか？", label.clone()),
                Action::DeletePlugin(w::Id {
                    id: id.clone(),
                    ..Default::default()
                }),
                gpui,
                cx,
            );
        },
    )
}

/// The open plugin settings form and the drafts its controls hold.
///
/// Controls are entities of their own, so the form creates them when it opens
/// — a render only borrows the window — and drops them when it closes.
#[derive(Default)]
pub(super) struct SettingForms {
    /// The plugin whose settings form is expanded, when one is.
    open: Option<String>,
    /// One control per declared setting of the open form, by setting key.
    controls: BTreeMap<String, Control>,
    /// Redraws the studio when a draft changes, so the save button and the
    /// required marks follow what is typed.
    _watchers: Vec<Subscription>,
}

/// One control of the open settings form.
enum Control {
    /// A text input, plain or masked; `cleared` marks a saved sensitive value
    /// the person asked to remove.
    Input {
        field: Entity<InputState>,
        cleared: bool,
    },
    /// A picked choice, kept as plain text because the select is controlled.
    Choice(String),
}

impl SettingForms {
    /// Whether the settings form of `plugin` is the open one.
    fn is_open(&self, plugin: &str) -> bool {
        self.open.as_deref() == Some(plugin)
    }

    /// Opens the settings form of `plugin`, or closes it when it already is.
    fn toggle(&mut self, plugin: &w::Plugin, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        if self.is_open(&plugin.id) {
            self.close();
            return;
        }
        self.close();
        let mut watchers = Vec::new();
        for setting in &plugin.settings {
            let control = if !setting.choices.is_empty() {
                Control::Choice(setting.value.clone())
            } else {
                // A sensitive value never comes back from the host, so its
                // input starts empty and says whether one is saved.
                let placeholder = if setting.sensitive && setting.configured {
                    "保存済み".to_owned()
                } else {
                    setting.title.clone()
                };
                let value = if setting.sensitive {
                    String::new()
                } else {
                    setting.value.clone()
                };
                let masked = setting.sensitive;
                let field = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .default_value(value)
                        .masked(masked)
                });
                watchers.push(cx.subscribe(&field, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                }));
                Control::Input {
                    field,
                    cleared: false,
                }
            };
            self.controls.insert(setting.key.clone(), control);
        }
        self._watchers = watchers;
        self.open = Some(plugin.id.clone());
    }

    /// Closes the open form, dropping its controls and their watchers.
    pub(super) fn close(&mut self) {
        self.open = None;
        self.controls.clear();
        self._watchers.clear();
    }

    /// Closes the open form when the host's answer no longer declares the
    /// settings it was built from, so a stale control never edits a dead key.
    pub(super) fn retain(&mut self, plugins: &[w::Plugin]) {
        let Some(id) = self.open.clone() else {
            return;
        };
        let intact = plugins
            .iter()
            .find(|plugin| plugin.id == id)
            .is_some_and(|plugin| {
                plugin.settings.len() == self.controls.len()
                    && plugin
                        .settings
                        .iter()
                        .all(|setting| self.controls.contains_key(&setting.key))
            });
        if !intact {
            self.close();
        }
    }

    /// Records a picked choice, so the controlled select keeps it.
    fn set_choice(&mut self, key: &str, value: String) {
        if let Some(Control::Choice(draft)) = self.controls.get_mut(key) {
            *draft = value;
        }
    }

    /// Marks a saved sensitive value as cleared, or restores it.
    fn set_cleared(
        &mut self,
        key: &str,
        cleared: bool,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        if let Some(Control::Input {
            field,
            cleared: flag,
        }) = self.controls.get_mut(key)
        {
            *flag = cleared;
            if cleared {
                field.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
    }

    /// The plain drafts the open form holds, for the save logic.
    fn drafts(&self, declarations: &[w::PluginSetting], cx: &App) -> BTreeMap<String, Draft> {
        declarations
            .iter()
            .filter_map(|setting| {
                let control = self.controls.get(&setting.key)?;
                let draft = match control {
                    Control::Choice(value) => Draft::Text(value.clone()),
                    Control::Input { field, cleared } => {
                        if setting.sensitive {
                            let typed = field.read(cx).unmask_value().trim().to_owned();
                            if !typed.is_empty() {
                                Draft::Secret(Some(typed))
                            } else if *cleared {
                                Draft::Secret(Some(String::new()))
                            } else {
                                Draft::Secret(None)
                            }
                        } else {
                            Draft::Text(field.read(cx).value().trim().to_owned())
                        }
                    }
                };
                Some((setting.key.clone(), draft))
            })
            .collect()
    }
}

/// The draft of one control as plain data, so the save logic stays testable.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Draft {
    /// Free text or a picked choice: the current text.
    Text(String),
    /// A sensitive value: `None` while untouched, `Some` with the new value
    /// once one is typed, `Some("")` when the saved one was cleared.
    Secret(Option<String>),
}

/// The setting values one form saves, by key.
///
/// Only what the person changed goes out: a text or choice key whose draft
/// still matches the declared value is left out, a sensitive key goes out only
/// when a new value was typed or the saved one was explicitly cleared, and an
/// empty value removes the saved one.
fn settings_to_save(
    declarations: &[w::PluginSetting],
    drafts: &BTreeMap<String, Draft>,
) -> BTreeMap<String, String> {
    let mut save = BTreeMap::new();
    for setting in declarations {
        let Some(draft) = drafts.get(&setting.key) else {
            continue;
        };
        match draft {
            Draft::Text(text) => {
                let text = text.trim();
                if text != setting.value.trim() {
                    save.insert(setting.key.clone(), text.to_owned());
                }
            }
            Draft::Secret(None) => {}
            Draft::Secret(Some(value)) => {
                save.insert(setting.key.clone(), value.trim().to_owned());
            }
        }
    }
    save
}

/// The required settings that still have no value, by key.
///
/// A sensitive setting counts as filled when one is saved and the form did not
/// clear it, or when a new value was typed; any other setting counts when its
/// draft — which starts at the saved value — is not empty.
fn missing_required(
    declarations: &[w::PluginSetting],
    drafts: &BTreeMap<String, Draft>,
) -> Vec<String> {
    declarations
        .iter()
        .filter(|setting| setting.required)
        .filter(|setting| match drafts.get(&setting.key) {
            Some(Draft::Text(text)) => text.trim().is_empty(),
            Some(Draft::Secret(Some(value))) => value.trim().is_empty(),
            Some(Draft::Secret(None)) => !setting.configured,
            None => {
                if setting.sensitive {
                    !setting.configured
                } else {
                    setting.value.trim().is_empty()
                }
            }
        })
        .map(|setting| setting.key.clone())
        .collect()
}

/// The form a plugin's declared settings generate, one control per setting.
fn settings_form(
    settings: &Settings,
    plugin: &w::Plugin,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let drafts = settings.plugin_forms.drafts(&plugin.settings, cx);
    let changed = settings_to_save(&plugin.settings, &drafts);
    let missing = missing_required(&plugin.settings, &drafts);
    let save_id = plugin.id.clone();
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(12.))
        .v_flex()
        .gap(px(10.))
        .children(
            plugin
                .settings
                .iter()
                .map(|setting| setting_field(settings, plugin, setting, theme, cx)),
        )
        .when(!missing.is_empty(), |this| {
            let names = missing
                .iter()
                .filter_map(|key| {
                    plugin
                        .settings
                        .iter()
                        .find(|setting| &setting.key == key)
                        .map(|setting| setting.title.clone())
                })
                .collect::<Vec<_>>()
                .join("・");
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.amber_fg)
                    .child(format!("必須の設定が空です: {names}")),
            )
        })
        .child(
            div()
                .w_full()
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.ink_muted)
                        .child(
                            "変更した項目だけ保存します。空にした項目は保存済みの値を削除します。",
                        ),
                )
                .child(widgets::action_button(
                    format!("plugin-settings-save-{save_id}"),
                    "保存",
                    ButtonStyle::new(Tone::Primary)
                        .icon(Icon::Check)
                        .enabled(!changed.is_empty()),
                    cx,
                    move |window, _, cx| {
                        let settings = window.editor();
                        let Some(plugin) = settings
                            .data
                            .plugins
                            .iter()
                            .find(|plugin| plugin.id == save_id)
                            .cloned()
                        else {
                            return;
                        };
                        let drafts = settings.plugin_forms.drafts(&plugin.settings, cx);
                        let changed = settings_to_save(&plugin.settings, &drafts);
                        if changed.is_empty() {
                            return;
                        }
                        settings.plugin_forms.close();
                        window.apply_settings(
                            Action::PutPlugin(w::PluginChange {
                                id: plugin.id.clone(),
                                settings: changed.into_iter().collect(),
                                ..Default::default()
                            }),
                            cx,
                        );
                    },
                )),
        )
        .into_any_element()
}

/// One declared setting as a labelled control, generated from its declaration.
fn setting_field(
    settings: &Settings,
    plugin: &w::Plugin,
    setting: &w::PluginSetting,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let title = if setting.required {
        format!("{}（必須）", setting.title)
    } else {
        setting.title.clone()
    };
    let cleared = matches!(
        settings.plugin_forms.controls.get(&setting.key),
        Some(Control::Input { cleared: true, .. })
    );
    let control = match settings.plugin_forms.controls.get(&setting.key) {
        Some(Control::Choice(value)) => {
            let key = setting.key.clone();
            let choices = setting.choices.iter().cloned().map(Choice::plain).collect();
            ChoiceField {
                id: format!("plugin-setting-{}-{}", plugin.id, setting.key),
                selected: value.clone(),
                placeholder: "選んでください",
                choices,
                on_select: widgets::deferred_value(cx, move |window, value: &String, _, cx| {
                    window.editor().plugin_forms.set_choice(&key, value.clone());
                    cx.notify();
                }),
            }
            .into_any_element()
        }
        Some(Control::Input { field, .. }) => {
            let input = Input::new(field);
            let input = if setting.sensitive {
                input.mask_toggle()
            } else {
                input
            };
            if setting.sensitive && setting.configured {
                // The saved key never comes back: an empty input keeps it,
                // this button is the explicit clear that removes it.
                let key = setting.key.clone();
                let clearing = cleared;
                div()
                    .w_full()
                    .h_flex()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(input))
                    .child(widgets::action_button(
                        format!("plugin-setting-clear-{}-{}", plugin.id, setting.key),
                        if clearing {
                            "削除を取り消す"
                        } else {
                            "保存済みを削除"
                        },
                        ButtonStyle::new(if clearing { Tone::Soft } else { Tone::Ghost })
                            .icon(Icon::Trash),
                        cx,
                        move |window, gpui, cx| {
                            let settings = window.editor();
                            settings.plugin_forms.set_cleared(&key, !clearing, gpui, cx);
                            cx.notify();
                        },
                    ))
                    .into_any_element()
            } else {
                input.into_any_element()
            }
        }
        None => div().into_any_element(),
    };
    div()
        .w_full()
        .min_w_0()
        .v_flex()
        .gap(px(4.))
        .child(widgets::labeled_field(title, control, theme))
        .when(!setting.description.is_empty(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(setting.description.clone()),
            )
        })
        .when(setting.sensitive, |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(if !setting.configured {
                        "保存済みの値は表示されません。"
                    } else if cleared {
                        "保存すると、保存済みの値を削除します。"
                    } else {
                        "空欄のまま保存すると、保存済みの値を保持します。"
                    }),
            )
        })
        .into_any_element()
}

/// The select a declared choice renders as.
///
/// The shared [`Picker`] keys its element id on a `'static` str, which a
/// plugin and setting key cannot be, so this composes the same select here
/// with an id built from those keys.
#[derive(IntoElement)]
struct ChoiceField<F: Fn(String, &mut GpuiWindow, &mut App) + 'static> {
    id: String,
    selected: String,
    placeholder: &'static str,
    choices: Vec<Choice>,
    on_select: F,
}

impl<F: Fn(String, &mut GpuiWindow, &mut App) + 'static> RenderOnce for ChoiceField<F> {
    fn render(self, window: &mut GpuiWindow, cx: &mut App) -> impl IntoElement {
        let mut hash = DefaultHasher::new();
        self.choices.hash(&mut hash);
        let key = format!("{}-{:x}", self.id, hash.finish());
        let index = self
            .choices
            .iter()
            .position(|item| item.value == self.selected)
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
        window.use_keyed_state(
            ("plugin-setting-confirm", state.entity_id()),
            cx,
            |window, cx| {
                window.subscribe(&state, cx, move |_, event, window, cx| {
                    if let SelectEvent::Confirm(Some(value)) = event {
                        (self.on_select)(value.clone(), window, cx);
                    }
                })
            },
        );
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

fn open_update(window: &mut Window, gpui: &mut GpuiWindow, cx: &mut Context<Window>, id: String) {
    let specs = [FieldSpec::line(
        "新版のマニフェストが入ったフォルダー",
        String::new(),
    )];
    window.editor().open(Form::Plugin, id, specs, gpui, cx);
}

fn client_plugins_header(
    local: &crate::Local,
    add_open: bool,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(12.))
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .v_flex()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("端末プラグイン"),
                )
                .child(div().text_xs().text_color(theme.ink_muted).child(format!(
                    "{} 件が有効",
                    local.plugin_rows.iter().filter(|p| p.active).count()
                ))),
        )
        .child(widgets::action_button(
            "client-plugin-add",
            if add_open {
                "閉じる"
            } else {
                "追加・更新"
            },
            ButtonStyle::new(Tone::Ghost).icon(Icon::Plus),
            cx,
            move |window, gpui, cx| {
                if window.editor().creating(Form::ClientPlugin) {
                    window.editor().close_form();
                } else {
                    let specs = [FieldSpec::line(
                        "マニフェストが入った端末フォルダー",
                        String::new(),
                    )];
                    let settings = window.editor();
                    settings.open(Form::ClientPlugin, String::new(), specs, gpui, cx);
                }
                cx.notify();
            },
        ))
        .into_any_element()
}

fn client_plugins(local: &crate::Local, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    local
        .plugin_rows
        .iter()
        .map(|row| {
            let id = row.id.clone();
            let cancel_id = row.id.clone();
            let remove_id = row.id.clone();
            let enabled = row.enabled;
            // What this plugin is fetching now, in this row, while it runs.
            let downloading = row.download.describes(&row.id);
            let note = note(row);
            // What turning it on does here, shown before anything is fetched.
            let to_enable = row.to_enable.clone();
            div()
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(px(16.))
                .py(px(8.))
                .h_flex()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .v_flex()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.ink)
                                .truncate()
                                .child(format!("{}  {}", row.name, row.version)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.ink_muted)
                                .truncate()
                                .child(note),
                        )
                        .children(to_enable.map(|text| {
                            div()
                                .text_xs()
                                .text_color(theme.ink_placeholder)
                                .child(text)
                        })),
                )
                .child(crate::ui::widgets::toggle_switch(
                    format!("desktop-plugin-toggle-{id}"),
                    enabled,
                    true,
                    theme,
                    widgets::deferred(cx, move |window, _, cx| {
                        window.apply_settings(
                            Action::ClientPlugin(crate::plugins::Change::Enable(
                                id.clone(),
                                !enabled,
                            )),
                            cx,
                        );
                    }),
                ))
                .when(downloading.is_some(), |this| {
                    // The row holds the handle the download reports through, so
                    // stopping it needs no round trip to the connection.
                    let progress = row.download.clone();
                    this.child(widgets::action_button(
                        format!("desktop-plugin-cancel-{cancel_id}"),
                        "取り消す",
                        ButtonStyle::new(Tone::Soft),
                        cx,
                        move |window, _, cx| {
                            if progress.cancel() {
                                window.say("取得を取り消しています。");
                            }
                            cx.notify();
                        },
                    ))
                })
                .when(row.removable, |this| {
                    let name = format!("{}  {}", row.name, row.version);
                    this.child(widgets::action_button(
                        format!("desktop-plugin-remove-{remove_id}"),
                        "登録解除",
                        ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
                        cx,
                        move |window, gpui, cx| {
                            window.confirm_action(
                                Confirmation::delete(
                                    "追加した端末プラグインの登録を解除しますか？",
                                    name.clone(),
                                ),
                                Action::ClientPlugin(crate::plugins::Change::Remove(
                                    remove_id.clone(),
                                )),
                                gpui,
                                cx,
                            );
                        },
                    ))
                })
                .into_any_element()
        })
        .collect()
}

/// The line under a desktop plugin's name: where it came from, why it cannot
/// run, or what it is fetching right now.
fn note(row: &crate::plugins::Row) -> String {
    let source = if row.bundled {
        "組み込み"
    } else {
        "ユーザー"
    };
    // Why it cannot run, or what it is fetching now.
    let state = row
        .status
        .clone()
        .or_else(|| row.download.describes(&row.id));
    match (row.enabled && !row.active, state) {
        (true, Some(reason)) => format!("{source}・読み込み失敗（{reason}）"),
        (true, None) => format!("{source}・読み込み失敗"),
        (false, Some(reason)) => reason,
        (false, None) => source.to_owned(),
    }
}

fn danger_card(theme: &Theme, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .rounded(px(14.))
        .bg(theme.danger_soft)
        .border_1()
        .border_color(theme.danger)
        .px(px(16.))
        .py(px(14.))
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .v_flex()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.danger_fg)
                        .child("データ消去"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.danger_fg)
                        .child("会話・作業履歴、記憶、スキルを初期化します（接続設定は保持）"),
                ),
        )
        .child(widgets::action_button(
            "reset-history",
            "履歴を消去",
            ButtonStyle::new(Tone::Danger).icon(Icon::Trash),
            cx,
            |window, gpui, cx| window.confirm_reset(gpui, cx),
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{Row, download};

    fn row(download: download::Progress) -> Row {
        Row {
            id: "computer-use".into(),
            name: "画面操作".into(),
            version: "1.0.0".into(),
            bundled: true,
            enabled: false,
            active: false,
            removable: false,
            status: None,
            to_enable: None,
            download,
        }
    }

    /// While a plugin's programs are being fetched, its own row says so instead
    /// of where it came from.
    #[test]
    fn a_running_download_is_written_in_its_row() {
        let quiet = row(download::Progress::default());
        assert_eq!(note(&quiet), "組み込み");
        let fetching = row(download::Progress::reporting(
            "computer-use",
            "cua-driver",
            8_388_608,
            33_826_261,
        ));
        let text = note(&fetching);
        assert!(text.contains("cua-driver を取得しています"), "{text}");
        assert!(text.contains("8.0 / 32.3 MB"), "{text}");
        // Another plugin's fetch is not this row's business.
        let other = row(download::Progress::reporting("someone-else", "tool", 1, 2));
        assert_eq!(note(&other), "組み込み");
    }

    /// What went wrong outranks nothing at all: a plugin that cannot run says
    /// why, before it says where it came from.
    #[test]
    fn a_plugin_that_cannot_run_says_why() {
        let mut broken = row(download::Progress::default());
        broken.enabled = true;
        assert_eq!(note(&broken), "組み込み・読み込み失敗");
        broken.status = Some("目の前の窓を読めません".into());
        assert_eq!(
            note(&broken),
            "組み込み・読み込み失敗（目の前の窓を読めません）"
        );
    }

    fn setting(key: &str, value: &str) -> w::PluginSetting {
        w::PluginSetting {
            key: key.into(),
            title: key.into(),
            value: value.into(),
            ..Default::default()
        }
    }

    fn sensitive(key: &str, configured: bool) -> w::PluginSetting {
        w::PluginSetting {
            key: key.into(),
            title: key.into(),
            sensitive: true,
            configured,
            ..Default::default()
        }
    }

    /// A draft that still matches the declared value goes out with nothing.
    #[test]
    fn unchanged_keys_are_not_sent() {
        let declarations = [
            setting("endpoint", "https://example.com"),
            setting("region", "jp"),
        ];
        let drafts = BTreeMap::from([
            (
                "endpoint".to_owned(),
                Draft::Text("https://example.com".to_owned()),
            ),
            ("region".to_owned(), Draft::Text("jp".to_owned())),
        ]);
        assert!(settings_to_save(&declarations, &drafts).is_empty());
        // A key with no draft at all is not sent either.
        assert!(settings_to_save(&declarations, &BTreeMap::new()).is_empty());
    }

    /// Only the changed keys go out, and an empty value removes the saved one.
    #[test]
    fn only_changed_keys_are_sent_and_empty_removes() {
        let declarations = [
            setting("endpoint", "https://example.com"),
            setting("region", "jp"),
        ];
        let drafts = BTreeMap::from([
            (
                "endpoint".to_owned(),
                Draft::Text("https://other.example.com".to_owned()),
            ),
            ("region".to_owned(), Draft::Text(String::new())),
        ]);
        let save = settings_to_save(&declarations, &drafts);
        assert_eq!(save.len(), 2);
        assert_eq!(
            save.get("endpoint").map(String::as_str),
            Some("https://other.example.com")
        );
        assert_eq!(save.get("region").map(String::as_str), Some(""));
    }

    /// A sensitive key goes out only when a new value was typed or the saved
    /// one was explicitly cleared; an untouched input keeps the saved value.
    #[test]
    fn a_sensitive_key_is_sent_only_when_typed_or_cleared() {
        let declarations = [sensitive("api_key", true)];
        let untouched = BTreeMap::from([("api_key".to_owned(), Draft::Secret(None))]);
        assert!(settings_to_save(&declarations, &untouched).is_empty());

        let typed = BTreeMap::from([(
            "api_key".to_owned(),
            Draft::Secret(Some("new-key".to_owned())),
        )]);
        assert_eq!(
            settings_to_save(&declarations, &typed)
                .get("api_key")
                .map(String::as_str),
            Some("new-key")
        );

        let cleared = BTreeMap::from([("api_key".to_owned(), Draft::Secret(Some(String::new())))]);
        assert_eq!(
            settings_to_save(&declarations, &cleared)
                .get("api_key")
                .map(String::as_str),
            Some("")
        );
    }

    /// A required setting with no value is reported, by key, until it is filled.
    #[test]
    fn required_missing_is_detected() {
        let mut endpoint = setting("endpoint", "");
        endpoint.required = true;
        let mut api_key = sensitive("api_key", false);
        api_key.required = true;
        let region = setting("region", "");
        let declarations = [endpoint, api_key, region];

        let empty = BTreeMap::from([
            ("endpoint".to_owned(), Draft::Text(String::new())),
            ("api_key".to_owned(), Draft::Secret(None)),
            ("region".to_owned(), Draft::Text(String::new())),
        ]);
        assert_eq!(
            missing_required(&declarations, &empty),
            vec!["endpoint".to_owned(), "api_key".to_owned()]
        );

        let filled = BTreeMap::from([
            (
                "endpoint".to_owned(),
                Draft::Text("https://example.com".to_owned()),
            ),
            ("api_key".to_owned(), Draft::Secret(Some("key".to_owned()))),
            ("region".to_owned(), Draft::Text(String::new())),
        ]);
        assert_eq!(missing_required(&declarations, &filled), [] as [String; 0]);
    }

    /// A saved sensitive value counts as filled until the form clears it.
    #[test]
    fn a_saved_sensitive_value_counts_until_cleared() {
        let mut api_key = sensitive("api_key", true);
        api_key.required = true;
        let declarations = [api_key];

        let untouched = BTreeMap::from([("api_key".to_owned(), Draft::Secret(None))]);
        assert_eq!(
            missing_required(&declarations, &untouched),
            [] as [String; 0]
        );

        let cleared = BTreeMap::from([("api_key".to_owned(), Draft::Secret(Some(String::new())))]);
        assert_eq!(
            missing_required(&declarations, &cleared),
            vec!["api_key".to_owned()]
        );
    }
}
