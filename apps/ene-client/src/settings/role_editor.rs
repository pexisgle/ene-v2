//! The inline role assignment editor under the role assignment table.
//!
//! Picking a role opens it here: the connection picker chooses the receiver,
//! the shared searchable picker chooses the model, and an
//! embedding assignment also carries its vector width.

use super::*;
use crate::ui::widgets::ButtonStyle;
use gpui::component::input::InputEvent;

/// The form's fields, in the order the editor saves them: the model's id, its
/// settings, and the context window a person may set over them.
const MODEL: usize = 0;
const SETTINGS: usize = 1;
const CONTEXT: usize = 2;

/// What the context window field asks for.
const CONTEXT_LABEL: &str = "文脈ウィンドウ（トークン。空欄なら接続先か models.dev から取得）";

/// What the pictures control offers: 自動 leaves the answer to the host, which
/// reads it from the model, and the other two overrule it either way.
const PICTURES: [&str; 3] = ["自動", "渡す", "渡さない"];

const PICTURES_LABEL: &str = "画像（画面のスクリーンショットなど）";

/// Whether `preset` is the one that serves `connection`: the same kind,
/// adapter, plugin and provider. A built-in preset and its connection leave the
/// last two empty, and a plugin's carry both.
pub(super) fn describes(preset: &w::ProviderPreset, connection: &w::Connection) -> bool {
    preset.kind.as_known() == connection.kind.as_known()
        && preset.adapter == connection.adapter
        && preset.plugin_id == connection.plugin_id
        && preset.provider == connection.provider
}

/// Whether a connection serves `role`: the host lists a preset for every
/// connection it offers, including the ones enabled plugins add, so a
/// connection without one serves nothing.
pub(super) fn available(
    presets: &[w::ProviderPreset],
    connection: &w::Connection,
    role: Role,
) -> bool {
    if !connection.enabled {
        return false;
    }
    match connection.kind.as_known() {
        Some(w::ProviderKind::Model) => presets
            .iter()
            .any(|preset| describes(preset, connection) && preset.roles.contains(&role.into())),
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
    let context = w::ModelParams::parse(&params)
        .ok()
        .and_then(|params| params.context_window)
        .map_or_else(String::new, |window| window.to_string());
    settings.role = role;
    settings.connection = connection;
    settings.companion = companion.clone();
    let specs = [
        FieldSpec::line("モデル ID", model),
        FieldSpec::multi("モデルの設定（JSON。例: {\"language\":\"ja\"}）", params, 2),
        FieldSpec::line(CONTEXT_LABEL, context),
    ];
    settings.open(Form::Role, companion.id.clone(), specs, gpui, cx);
    watch_context(settings, gpui, cx);
}

/// Keeps the context window the person types in the settings JSON beside it,
/// so the JSON stays the one thing an assignment is read from.
fn watch_context(settings: &mut Settings, window: &mut GpuiWindow, cx: &mut Context<Window>) {
    let Some(FieldInput::Line(input)) = settings.fields.get(CONTEXT).map(|(_, field)| field) else {
        return;
    };
    let input = input.clone();
    let watcher = cx.subscribe_in(
        &input,
        window,
        move |window, _, event: &InputEvent, gpui, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let text = window
                .editor()
                .fields
                .get(CONTEXT)
                .map_or_else(String::new, |(_, field)| field.text(cx));
            let json = window
                .editor()
                .fields
                .get(SETTINGS)
                .map_or_else(String::new, |(_, field)| field.text(cx));
            if let Some(json) = with_context(&json, &text) {
                window.editor().set_field_value(SETTINGS, json, gpui, cx);
            }
            cx.notify();
        },
    );
    settings.field_watchers().push(watcher);
}

/// The settings JSON with the assignment's context window set to `text`, or
/// without it when nothing is typed; `None` when the JSON cannot be read or the
/// text is not a window a model could have.
fn with_context(json: &str, text: &str) -> Option<String> {
    let mut map: serde_json::Map<String, serde_json::Value> = if json.trim().is_empty() {
        serde_json::Map::new()
    } else {
        serde_json::from_str(json).ok()?
    };
    match text.trim() {
        "" => {
            map.remove("context_window");
        }
        text => {
            let tokens = text.replace([',', '_'], "").parse().ok()?;
            if !w::CONTEXT_WINDOW_RANGE.contains(&tokens) {
                return None;
            }
            map.insert("context_window".into(), tokens.into());
        }
    }
    Some(if map.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(map).to_string()
    })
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
    let id = settings.fields.get(MODEL)?.1.text(cx);
    settings
        .listed(&settings.connection.id)
        .iter()
        .find(|model| model.id == id)
}

/// The context window of a language model: the number the host resolved and
/// where it learned it, over the field a person may type their own into.
fn context_setting(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Option<AnyElement> {
    if settings.role.kind() != Some(w::ModelKind::Language) {
        return None;
    }
    let field = settings
        .fields
        .get(CONTEXT)
        .map(|(_, field)| widgets::labeled_field(CONTEXT_LABEL, field.render(), theme));
    let note = context_note(settings, cx);
    Some(
        div()
            .w_full()
            .v_flex()
            .gap(px(6.))
            .children(field)
            .children(note.map(|note| hint(note, theme)))
            .into_any_element(),
    )
}

/// A muted line under a field: what is in effect, in a few words.
fn hint(text: String, theme: &Theme) -> AnyElement {
    div()
        .w_full()
        .text_xs()
        .text_color(theme.ink_muted)
        .child(text)
        .into_any_element()
}

/// What the settings say the model's context holds, and where the number came
/// from: the one typed here, else the one the host resolved.
fn context_note(settings: &Settings, cx: &App) -> Option<String> {
    let typed = settings
        .fields
        .get(CONTEXT)
        .map_or_else(String::new, |(_, field)| field.text(cx));
    if let Some(tokens) = context_of(&typed) {
        return Some(format!("文脈 {} トークン（手入力）", grouped(tokens)));
    }
    let model = chosen(settings, cx)?;
    if model.context_window == 0 {
        return None;
    }
    let source = source_label(model.context_source.as_known());
    Some(format!(
        "文脈 {} トークン（{source}）",
        grouped(model.context_window)
    ))
}

/// How the settings name the place a window came from.
fn source_label(source: Option<w::ContextSource>) -> &'static str {
    match source {
        Some(w::ContextSource::Manual) => "手入力",
        Some(w::ContextSource::Endpoint) => "接続先から取得",
        Some(w::ContextSource::Catalog) => "models.dev",
        Some(w::ContextSource::Definition) => "モデルの定義",
        _ => "不明のため既定値 16,000",
    }
}

/// The window a typed number names, when it is one a model could have.
fn context_of(text: &str) -> Option<u32> {
    let tokens = text.trim().replace([',', '_'], "").parse::<u32>().ok()?;
    w::CONTEXT_WINDOW_RANGE.contains(&tokens).then_some(tokens)
}

/// A token count the way the settings spell it: `128,000`.
fn grouped(tokens: u32) -> String {
    let digits = tokens.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A picker for each choice the chosen model takes, written into its JSON.
fn choice_settings(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Vec<AnyElement> {
    let Some(model) = chosen(settings, cx) else {
        return Vec::new();
    };
    let json = settings
        .fields
        .get(SETTINGS)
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
                    .get(SETTINGS)
                    .map_or_else(String::new, |(_, field)| field.text(cx));
                if let Some(json) = with_setting(&json, &key, value) {
                    editor.set_field_value(SETTINGS, json, gpui, cx);
                }
                cx.notify();
            });
            widgets::labeled_field(
                field.label.clone(),
                Picker {
                    id: "role-setting".into(),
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

/// The settings JSON with the assignment's picture answer set to `choice`:
/// `true` or `false` for the answers a person gives, and absent for 自動,
/// which leaves the host to read the model.
fn with_pictures(json: &str, choice: &str) -> Option<String> {
    let mut map: serde_json::Map<String, serde_json::Value> = if json.trim().is_empty() {
        serde_json::Map::new()
    } else {
        serde_json::from_str(json).ok()?
    };
    match choice {
        "渡す" => map.insert("image_input".into(), true.into()),
        "渡さない" => map.insert("image_input".into(), false.into()),
        _ => map.remove("image_input"),
    };
    Some(if map.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(map).to_string()
    })
}

/// Whether the assignment's settings answer the picture question, when the
/// person gave an answer at all.
fn pictured(json: &str) -> Option<bool> {
    let saved: serde_json::Value = serde_json::from_str(json).ok()?;
    saved.get("image_input")?.as_bool()
}

/// The pictures the assignment gives the model: the answer typed here, else
/// what the host listed the model as reading, else nothing known — the list
/// may not be fetched yet, and 自動 leaves the question to the host.
fn pictures_in_effect(settings: &Settings, cx: &App) -> Option<bool> {
    pictured(&settings_json(settings, cx))
        .or_else(|| chosen(settings, cx).map(|model| model.image_input))
}

/// What the model is given of a tool's picture, and the one thing a person
/// should know before passing them.
fn pictures_note(settings: &Settings, cx: &App) -> &'static str {
    pictures_text(pictures_in_effect(settings, cx))
}

/// The note the picture answer earns: a person's answer as it stands, and an
/// unknown one never claiming the picture is withheld.
fn pictures_text(answer: Option<bool>) -> &'static str {
    match answer {
        Some(true) => {
            "画像あり（渡す画像は画面のスクリーンショットで、モデルのプロバイダーへ送信されます）"
        }
        Some(false) => "画像なし（画面のスクリーンショットは文字だけで渡されます）",
        None => {
            "モデルが画像を読める場合、画面のスクリーンショットもモデルのプロバイダーへ送信されます（「モデル一覧を取得」で確認できます）"
        }
    }
}

/// The settings JSON the form holds, as a person may have edited it.
fn settings_json(settings: &Settings, cx: &App) -> String {
    settings
        .fields
        .get(SETTINGS)
        .map_or_else(String::new, |(_, field)| field.text(cx))
}

/// A picker for the pictures a language model is given, written into its JSON.
fn pictures_setting(
    settings: &Settings,
    theme: &Theme,
    cx: &Context<Window>,
) -> Option<AnyElement> {
    if settings.role.kind() != Some(w::ModelKind::Language) {
        return None;
    }
    let selected = match pictured(&settings_json(settings, cx)) {
        Some(true) => "渡す",
        Some(false) => "渡さない",
        None => "自動",
    };
    let select = widgets::deferred_value(cx, |window, value: &String, gpui, cx| {
        let editor = window.editor();
        let json = editor
            .fields
            .get(SETTINGS)
            .map_or_else(String::new, |(_, field)| field.text(cx));
        if let Some(json) = with_pictures(&json, value) {
            editor.set_field_value(SETTINGS, json, gpui, cx);
        }
        cx.notify();
    });
    Some(
        div()
            .w_full()
            .v_flex()
            .gap(px(6.))
            .child(widgets::labeled_field(
                PICTURES_LABEL,
                Picker {
                    id: "role-pictures".into(),
                    selected: selected.to_owned(),
                    placeholder: "自動",
                    choices: PICTURES
                        .iter()
                        .map(|choice| Choice {
                            value: (*choice).to_owned(),
                            label: (*choice).to_owned(),
                            detail: None,
                        })
                        .collect(),
                    on_select: select,
                },
                theme,
            ))
            .child(hint(pictures_note(settings, cx).to_owned(), theme))
            .into_any_element(),
    )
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
            settings.set_field_value(MODEL, String::new(), gpui, cx);
            settings.set_field_value(SETTINGS, String::new(), gpui, cx);
            // The number belonged to the model of the connection left behind.
            settings.set_field_value(CONTEXT, String::new(), gpui, cx);
            settings.connection = connection;
            cx.notify();
        }
    });
    let settings_json = settings
        .fields
        .get(SETTINGS)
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
                    id: "role-connection".into(),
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
        .children(context_setting(settings, &theme, cx))
        .children(pictures_setting(settings, &theme, cx))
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
        editor.set_field_value(MODEL, value.clone(), gpui, cx);
        let new = chosen(editor, cx).map_or_else(Vec::new, |model| model.settings.clone());
        let json = editor
            .fields
            .get(SETTINGS)
            .map_or_else(String::new, |(_, field)| field.text(cx));
        editor.set_field_value(SETTINGS, for_model(&json, &old, &new), gpui, cx);
        cx.notify();
    });
    block = block.child(widgets::labeled_field(
        "取得済みの候補から選択",
        Picker {
            id: "role-model".into(),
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
    let failed = install
        .reason
        .as_known()
        .filter(|reason| *reason != w::ErrorReason::Unspecified);
    if let Some(reason) = failed {
        status = format!("{status}　前回の失敗: {}", crate::network::explain(reason));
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
        let presets = [
            w::ProviderPreset {
                kind: w::ProviderKind::Model.into(),
                adapter: "voicevox".into(),
                roles: vec![Role::Synthesis.into()],
                ..Default::default()
            },
            w::ProviderPreset {
                kind: w::ProviderKind::Model.into(),
                adapter: "plugin".into(),
                plugin_id: "speech".into(),
                provider: "tts".into(),
                roles: vec![Role::Synthesis.into()],
                ..Default::default()
            },
        ];
        // A plugin's connection names the plugin and provider its preset names;
        // a built-in one leaves both empty.
        for (kind, adapter, plugin_id, provider, dialogue, synthesis) in [
            (w::ProviderKind::McpStdio, "", "", "", false, false),
            (w::ProviderKind::Agent, "", "", "", false, false),
            (w::ProviderKind::Model, "voicevox", "", "", false, true),
            (
                w::ProviderKind::Model,
                "plugin",
                "speech",
                "tts",
                false,
                true,
            ),
            (
                w::ProviderKind::Model,
                "plugin",
                "missing",
                "tts",
                false,
                false,
            ),
            (
                w::ProviderKind::Model,
                "plugin",
                "speech",
                "stt",
                false,
                false,
            ),
        ] {
            let mut connection = w::Connection {
                kind: kind.into(),
                adapter: adapter.into(),
                plugin_id: plugin_id.into(),
                provider: provider.into(),
                enabled: true,
                ..Default::default()
            };
            assert_eq!(available(&presets, &connection, Role::Dialogue), dialogue);
            assert_eq!(available(&presets, &connection, Role::Synthesis), synthesis);
            connection.enabled = false;
            assert!(!available(&presets, &connection, Role::Synthesis));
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

    /// The context window a person types is kept in the assignment's settings
    /// JSON, and clearing the field clears it there.
    #[test]
    fn a_typed_context_window_is_written_into_the_settings_json() {
        let json = with_context(r#"{"language":"ja"}"#, "131072").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"context_window":131072,"language":"ja"}"#)
        );
        let json = with_context(&json, "").expect("json");
        assert_eq!(same_json(&json), same_json(r#"{"language":"ja"}"#));
        // Thousands separators are how a person writes a large number.
        assert_eq!(
            same_json(&with_context("", "128,000").expect("json")),
            same_json(r#"{"context_window":128000}"#)
        );
        // Something that is not a window a model could have leaves the
        // settings as they were, rather than writing a number the host refuses.
        assert!(with_context(r#"{"language":"ja"}"#, "16").is_none());
        assert!(with_context(r#"{"language":"ja"}"#, "lots").is_none());
        assert!(with_context("not json", "128000").is_none());
    }

    /// The picture answer a person gives is kept in the assignment's settings
    /// JSON, and 自動 clears it so the host reads the model again.
    #[test]
    fn a_picture_answer_is_written_into_the_settings_json() {
        let json = with_pictures(r#"{"language":"ja"}"#, "渡す").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"image_input":true,"language":"ja"}"#)
        );
        assert_eq!(pictured(&json), Some(true));
        let json = with_pictures(&json, "渡さない").expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"image_input":false,"language":"ja"}"#)
        );
        assert_eq!(pictured(&json), Some(false));
        // 自動 leaves no answer behind, so the host decides from the model.
        let json = with_pictures(&json, "自動").expect("json");
        assert_eq!(same_json(&json), same_json(r#"{"language":"ja"}"#));
        assert_eq!(pictured(&json), None);
        // An answer is all the settings hold, and nothing holds nothing.
        assert_eq!(
            with_pictures("", "渡す").expect("json"),
            r#"{"image_input":true}"#
        );
        assert_eq!(with_pictures("", "自動").expect("json"), "");
        assert!(with_pictures("not json", "渡す").is_none());
    }

    /// An unknown picture answer must not claim the screenshot is withheld:
    /// the editor opens before the model list is fetched, and the host does
    /// pass the pictures when the model reads them.
    #[test]
    fn an_unknown_picture_answer_never_claims_the_picture_is_withheld() {
        assert!(pictures_text(None).contains("モデルが画像を読める場合"));
        assert!(!pictures_text(None).contains("画像なし"));
        assert_eq!(
            pictures_text(Some(true)),
            "画像あり（渡す画像は画面のスクリーンショットで、モデルのプロバイダーへ送信されます）"
        );
        assert_eq!(
            pictures_text(Some(false)),
            "画像なし（画面のスクリーンショットは文字だけで渡されます）"
        );
    }

    #[test]
    fn a_context_note_names_its_source_and_groups_the_number() {
        assert_eq!(
            source_label(Some(w::ContextSource::Endpoint)),
            "接続先から取得"
        );
        assert_eq!(source_label(Some(w::ContextSource::Catalog)), "models.dev");
        assert_eq!(source_label(Some(w::ContextSource::Manual)), "手入力");
        assert_eq!(
            source_label(Some(w::ContextSource::Default)),
            "不明のため既定値 16,000"
        );
        assert_eq!(grouped(128_000), "128,000");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_048_576), "1,048,576");
        // The field is read with the separators a person may type.
        assert_eq!(context_of(" 128,000 "), Some(128_000));
        assert_eq!(context_of("1_024"), Some(1_024));
        assert_eq!(context_of(""), None);
    }
}
