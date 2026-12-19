//! The inline role assignment editor under the role assignment table.
//!
//! Picking a role opens it here: the connection picker chooses the receiver,
//! the shared searchable picker chooses the model, and an
//! embedding assignment also carries its vector width.

use super::*;
use crate::ui::widgets::ButtonStyle;

pub(super) fn available(
    presets: &[w::ProviderPreset],
    plugins: &[w::Plugin],
    connection: &w::Connection,
    role: Role,
) -> bool {
    if !connection.enabled {
        return false;
    }
    match connection.kind.as_known() {
        Some(w::ProviderKind::Model) => {
            let plugin = connection.adapter == "plugin";
            if plugin
                && !plugins
                    .iter()
                    .any(|p| p.enabled && p.id == connection.plugin_id)
            {
                return false;
            }
            presets.iter().any(|preset| {
                preset.adapter == connection.adapter
                    && (!plugin
                        || (preset.plugin_id == connection.plugin_id
                            && preset.provider == connection.provider))
                    && preset.roles.contains(&role.into())
            })
        }
        _ => false,
    }
}

/// Opens the editor on one role of one companion, prefilled from its assignment.
pub(super) fn open(
    settings: &mut Settings,
    companion: &w::Companion,
    role: Role,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let assigned = companion
        .models
        .iter()
        .find(|selection| selection.role == role)
        .cloned();
    let mut candidates = settings
        .data
        .connections
        .iter()
        .filter(|c| settings.offers(c, role));
    let connection = match &assigned {
        Some(model) => candidates.find(|c| c.id == model.connection_id),
        None => candidates.next(),
    }
    .cloned()
    .unwrap_or_default();
    let (model, params) =
        assigned.map_or_default(|selection| (selection.model, selection.params_json));
    settings.role = role;
    settings.connection = connection;
    settings.companion = companion.clone();
    let specs = [
        FieldSpec::line("モデル ID", model),
        FieldSpec::multi("モデルの設定（JSON。例: {\"language\":\"ja\"}）", params, 2),
    ];
    settings.open(Form::Role, companion.id.clone(), specs, gpui, cx);
}

/// The settings JSON with `field` set to `value`, or without it when the
/// value is empty; `None` when the JSON cannot be read.
fn with_setting(json: &str, field: &w::SettingField, value: &str) -> Option<String> {
    let mut map: serde_json::Map<String, serde_json::Value> = if json.trim().is_empty() {
        serde_json::Map::new()
    } else {
        serde_json::from_str(json).ok()?
    };
    let value = value.trim();
    if value.is_empty() {
        map.remove(&field.key);
    } else if field.r#type == w::setting_field::Type::Number {
        map.insert(field.key.clone(), serde_json::from_str(value).ok()?);
    } else {
        map.insert(field.key.clone(), value.into());
    }
    Some(if map.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(map).to_string()
    })
}

/// The settings JSON once the model changes: the keys only the old model took
/// go, and the new model's defaults fill the keys it takes that are unset.
fn for_model(json: &str, old: &[w::SettingField], new: &[w::SettingField]) -> String {
    let mut json = json.to_owned();
    for field in old.iter().filter(|f| !new.iter().any(|n| n.key == f.key)) {
        json = with_setting(&json, field, "").unwrap_or(json);
    }
    for field in new.iter().filter(|f| !f.default_value.is_empty()) {
        let unset = serde_json::from_str::<serde_json::Value>(&json)
            .ok()
            .is_none_or(|value| value.get(&field.key).is_none());
        if unset {
            json = with_setting(&json, field, &field.default_value).unwrap_or(json);
        }
    }
    json
}

/// The selection the open editor saves, or `None` when its JSON cannot be read.
pub(super) fn selection(
    role: Role,
    connection_id: String,
    model: String,
    params: &str,
) -> Option<w::ModelSelection> {
    Some(w::ModelSelection {
        role: role.into(),
        connection_id,
        model,
        params_json: w::ModelParams::parse(params).ok()?.to_json(),
        ..Default::default()
    })
}

/// The listed model the open form names.
fn chosen<'a>(settings: &'a Settings, cx: &App) -> Option<&'a w::ModelInfo> {
    let id = settings.fields.first()?.1.text(cx);
    settings
        .listed(&settings.connection.id)
        .iter()
        .find(|model| model.id == id)
}

/// A picker for each choice the chosen model takes, written into its JSON.
fn choice_settings(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    let Some(model) = chosen(settings, cx) else {
        return Vec::new();
    };
    let json = settings
        .fields
        .get(1)
        .map_or_else(String::new, |(_, field)| field.text(cx));
    let saved: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
    model
        .settings
        .iter()
        .filter(|field| field.r#type == w::setting_field::Type::Choice)
        .map(|field| {
            let key = field.clone();
            let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
                let editor = window.editor();
                let json = editor
                    .fields
                    .get(1)
                    .map_or_else(String::new, |(_, field)| field.text(cx));
                if let Some(json) = with_setting(&json, &key, value) {
                    editor.set_field_value(1, json, gpui, cx);
                }
                cx.notify();
            });
            widgets::labeled_field(
                field.label.clone(),
                Picker {
                    id: "role-setting",
                    selected: saved
                        .get(&field.key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    placeholder: "選ぶ",
                    choices: field
                        .choices
                        .iter()
                        .map(|choice| Choice {
                            value: choice.value.clone(),
                            label: choice.label.clone(),
                            detail: None,
                        })
                        .collect(),
                    on_select: select,
                },
                theme,
            )
        })
        .collect()
}

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child(super::roles::face(settings.role).description),
        )
        .child(fields(settings, cx))
        .children(remove_assignment(settings, cx))
        .child(forms::footer(settings, Form::Role, cx))
        .into_any_element()
}

/// The receiver, the model and its settings, without the save buttons.
pub(super) fn fields(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let choices: Vec<_> = settings
        .data
        .connections
        .iter()
        .filter(|connection| settings.offers(connection, settings.role))
        .map(|connection| Choice {
            value: connection.id.clone(),
            label: connection.name.clone(),
            detail: None,
        })
        .collect();
    let no_choices = choices.is_empty();
    let select = widgets::deferred_value(cx, |window, id: &String, gpui, cx| {
        let settings = window.editor();
        if settings.connection.id == *id {
            return;
        }
        if let Some(connection) = settings
            .data
            .connections
            .iter()
            .find(|connection| connection.id == *id && settings.offers(connection, settings.role))
            .cloned()
        {
            settings.set_field_value(0, String::new(), gpui, cx);
            settings.set_field_value(1, String::new(), gpui, cx);
            settings.connection = connection;
            cx.notify();
        }
    });
    let settings_json = settings
        .fields
        .get(1)
        .map(|(_, field)| widgets::labeled_field("モデルの設定（詳細）", field.render(), &theme));
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
        .child(if no_choices {
            div()
                .text_sm()
                .text_color(theme.ink_muted)
                .child("この用途に使える接続先がありません。「プロバイダー」で追加または有効化してください。")
                .into_any_element()
        } else {
            widgets::labeled_field(
                "接続先",
                Picker {
                    id: "role-connection",
                    selected: settings.connection.id.clone(),
                    placeholder: "接続先を選ぶ",
                    choices,
                    on_select: select,
                },
                &theme,
            )
        })
        .child(model_picker(settings, &theme, cx))
        .children(install_row(settings, &theme, cx))
        .children(choice_settings(settings, &theme, cx))
        .children(settings_json)
        .child(widgets::action_button(
            "role-fetch-models",
            "モデル一覧を取得",
            ButtonStyle::new(Tone::Ghost)
                .icon(Icon::RefreshCw)
                .enabled(!settings.connection.id.is_empty()),
            cx,
            {
                let id = settings.connection.id.clone();
                let role = settings.role;
                move |window, _, cx| window.apply_settings(Action::Models(id.clone(), role), cx)
            },
        ))
        .into_any_element()
}

fn remove_assignment(settings: &Settings, cx: &Context<Window>) -> Option<AnyElement> {
    let mut companion = settings.companion.clone();
    let index = companion
        .models
        .iter()
        .position(|model| model.role == settings.role)?;
    companion.models.remove(index);
    Some(
        div()
            .h_flex()
            .child(widgets::action_button(
                "role-unassign",
                "割り当てを解除",
                Tone::Ghost,
                cx,
                move |window, _, cx| {
                    window.editor().close_form();
                    window.apply_settings(Action::PutCompanion(companion.clone()), cx);
                },
            ))
            .into_any_element(),
    )
}

/// How far a model the host downloads is, in a few words.
fn install_text(install: &w::InstallState) -> String {
    use w::install_state::Status;
    let gb = |mb: u64| format!("{:.1} GB", mb as f64 / 1024.0);
    let size = (install.download_mb > 0).then(|| gb(install.download_mb));
    match install.status.as_known() {
        Some(Status::Ready) => "導入済み".into(),
        Some(Status::Running) => {
            let step = size.map_or_else(
                || "準備中".to_owned(),
                |size| format!("ダウンロード中 {} / {size}", gb(install.done_mb)),
            );
            let stage = stage_note(&install.stage, install.download_mb > 0);
            if stage.is_empty() {
                step
            } else {
                format!("{step}（{stage}）")
            }
        }
        _ => [install.recommended.then(|| "おすすめ".to_owned()), size]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("・"),
    }
}

/// What the running install names, without the verb the size line already
/// says: while the host downloads it reports "…をダウンロード中", and a sized
/// line already opens with ダウンロード中, so only the thing is kept then.
fn stage_note(stage: &str, sized: bool) -> &str {
    match sized {
        true => stage.strip_suffix(" をダウンロード中").unwrap_or(stage),
        false => stage,
    }
}

/// The model ID field plus the shared searchable picker over the fetched list.
fn model_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let field = settings
        .fields
        .first()
        .map_or_else(|| div().into_any_element(), |(_, field)| field.render());
    let listed = settings.listed(&settings.connection.id);
    let mut block = div()
        .w_full()
        .v_flex()
        .gap(px(6.))
        .child(widgets::labeled_field("モデル ID", field, theme));
    if listed.is_empty() {
        return block
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child("モデル ID を入力するか、下のボタンで候補を取得してください。"),
            )
            .into_any_element();
    }
    let choices = listed
        .iter()
        .map(|model| Choice {
            value: model.id.clone(),
            label: if model.label.is_empty() {
                model.id.clone()
            } else {
                model.label.clone()
            },
            detail: model.install.as_option().map(install_text),
        })
        .collect();
    let selected = settings
        .fields
        .first()
        .map_or_else(String::new, |(_, field)| field.text(cx));
    let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
        let editor = window.editor();
        let old = chosen(editor, cx).map_or_else(Vec::new, |model| model.settings.clone());
        editor.set_field_value(0, value.clone(), gpui, cx);
        let new = chosen(editor, cx).map_or_else(Vec::new, |model| model.settings.clone());
        let json = editor
            .fields
            .get(1)
            .map_or_else(String::new, |(_, field)| field.text(cx));
        editor.set_field_value(1, for_model(&json, &old, &new), gpui, cx);
        cx.notify();
    });
    block = block.child(widgets::labeled_field(
        "取得済みの候補から選択",
        Picker {
            id: "role-model",
            placeholder: "モデルを選択",
            selected,
            choices,
            on_select: select,
        },
        theme,
    ));
    block.into_any_element()
}

/// Download, cancel or delete for a model the host runs itself.
fn install_row(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Option<AnyElement> {
    use w::install_state::Status;
    let model = chosen(settings, cx)?;
    let install = model.install.as_option()?;
    let target = w::ModelRef {
        connection_id: settings.connection.id.clone(),
        model_id: model.id.clone(),
        ..Default::default()
    };
    let role = settings.role;
    let (label, action) = match install.status.as_known() {
        Some(Status::Running) => ("取り消す", Action::CancelInstall(target)),
        Some(Status::Ready) => ("削除", Action::Uninstall(target, role)),
        // Downloading accepts the model's license, which the status names.
        _ => (
            if model.license.is_empty() {
                "ダウンロードして割り当てる"
            } else {
                "ライセンスに同意してダウンロード"
            },
            Action::Install(w::InstallRequest {
                target: Some(target).into(),
                assign_to: settings.companion.id.clone(),
                role: role.into(),
                ..Default::default()
            }),
        ),
    };
    let mut status = install_text(install);
    if !install.error.is_empty() {
        status = format!("{status}　前回の失敗: {}", super::explain(&install.error));
    }
    if !model.license.is_empty() {
        status = format!(
            "{status}　ライセンス: {} {}",
            model.license, model.license_url
        );
    }
    Some(
        div()
            .w_full()
            .h_flex()
            .gap(px(8.))
            // The status may be long (a download, a failure and a license), so
            // it wraps in the room the button leaves instead of running past
            // the panel and pushing the button out of view.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(status),
            )
            .child(div().flex_shrink_0().child(widgets::action_button(
                "role-install",
                label,
                Tone::Soft,
                cx,
                move |window, _, cx| window.apply_settings(action.clone(), cx),
            )))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_model_connections_can_be_assigned_and_voicevox_only_serves_synthesis() {
        let installed = [w::Plugin {
            id: "speech".into(),
            enabled: true,
            ..Default::default()
        }];
        let presets = [
            w::ProviderPreset {
                adapter: "voicevox".into(),
                roles: vec![Role::Synthesis.into()],
                ..Default::default()
            },
            w::ProviderPreset {
                adapter: "plugin".into(),
                plugin_id: "speech".into(),
                provider: "tts".into(),
                roles: vec![Role::Synthesis.into()],
                ..Default::default()
            },
        ];
        for (kind, adapter, plugin_id, dialogue, synthesis) in [
            (w::ProviderKind::Search, "", "", false, false),
            (w::ProviderKind::McpStdio, "", "", false, false),
            (w::ProviderKind::Agent, "", "", false, false),
            (w::ProviderKind::Model, "voicevox", "", false, true),
            (w::ProviderKind::Model, "plugin", "speech", false, true),
            (w::ProviderKind::Model, "plugin", "missing", false, false),
        ] {
            let mut connection = w::Connection {
                kind: kind.into(),
                adapter: adapter.into(),
                plugin_id: plugin_id.into(),
                provider: "tts".into(),
                enabled: true,
                ..Default::default()
            };
            assert_eq!(
                available(&presets, &installed, &connection, Role::Dialogue),
                dialogue
            );
            assert_eq!(
                available(&presets, &installed, &connection, Role::Synthesis),
                synthesis
            );
            connection.enabled = false;
            assert!(!available(
                &presets,
                &installed,
                &connection,
                Role::Synthesis
            ));
        }
    }

    fn same_json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).expect("json")
    }

    #[test]
    fn a_setting_writes_its_key_and_an_empty_value_removes_it() {
        let number = w::SettingField {
            key: "dimensions".into(),
            r#type: w::setting_field::Type::Number.into(),
            ..Default::default()
        };
        let choice = w::SettingField {
            key: "reasoning_effort".into(),
            r#type: w::setting_field::Type::Choice.into(),
            ..Default::default()
        };
        let json = with_setting(r#"{"language":"ja"}"#, &number, "768").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"dimensions":768,"language":"ja"}"#)
        );
        let json = with_setting(&json, &choice, "low").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"dimensions":768,"language":"ja","reasoning_effort":"low"}"#)
        );
        let json = with_setting(&json, &choice, "").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"dimensions":768,"language":"ja"}"#)
        );
        assert!(with_setting("not json", &choice, "low").is_none());
    }

    fn running(stage: &str, download_mb: u64, done_mb: u64) -> w::InstallState {
        w::InstallState {
            status: w::install_state::Status::Running.into(),
            stage: stage.into(),
            download_mb,
            done_mb,
            ..Default::default()
        }
    }

    #[test]
    fn a_running_install_shows_its_progress_and_names_the_step_only_once() {
        // The host downloads: the size line says so, so the stage only names
        // the thing being downloaded.
        assert_eq!(
            install_text(&running("voicevox 0.26.2 をダウンロード中", 1843, 12)),
            "ダウンロード中 0.0 GB / 1.8 GB（voicevox 0.26.2）"
        );
        // An unpacking or resolving step has no size, so it is the whole line.
        assert_eq!(
            install_text(&running("voicevox を展開中", 0, 0)),
            "準備中（voicevox を展開中）"
        );
        assert_eq!(
            install_text(&running("環境を調べています", 0, 0)),
            "準備中（環境を調べています）"
        );
        assert_eq!(install_text(&running("", 0, 0)), "準備中");
        assert_eq!(
            install_text(&running("voicevox 0.26.2 をダウンロード中", 1843, 12))
                .matches("ダウンロード中")
                .count(),
            1
        );
    }

    #[test]
    fn a_new_model_drops_the_settings_only_the_old_one_took_and_gains_its_defaults() {
        let field = |key: &str, default: &str| w::SettingField {
            key: key.into(),
            r#type: w::setting_field::Type::Number.into(),
            default_value: default.into(),
            ..Default::default()
        };
        let old = [field("reasoning_effort", "")];
        let new = [field("dimensions", "1024")];
        let json = for_model(r#"{"reasoning_effort":"low","language":"ja"}"#, &old, &new);
        assert_eq!(
            same_json(&json),
            same_json(r#"{"dimensions":1024,"language":"ja"}"#)
        );
    }
}
