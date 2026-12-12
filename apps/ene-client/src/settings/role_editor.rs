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
    let model = assigned
        .as_ref()
        .map_or_else(String::new, |selection| selection.model.clone());
    let mut params = assigned
        .as_ref()
        .map(w::ModelParams::of)
        .unwrap_or_default();
    let dimensions = if assigned.is_some() {
        params.dimensions()
    } else {
        embedding_preset(&settings.presets, &connection).map_or(0, |p| p.embedding_dimensions)
    };
    settings.role = role;
    settings.connection = connection;
    settings.companion = companion.clone();
    settings.reasoning_effort = params.effort();
    // The effort and the width have their own controls; the rest of the
    // model's settings are edited as they are saved.
    params.reasoning_effort = None;
    params.dimensions = None;
    let specs = [
        FieldSpec::line("モデル ID", model),
        FieldSpec::line("次元数（埋め込みのみ）", dimensions_text(dimensions)),
        FieldSpec::multi(
            "モデルの設定（JSON。例: {\"language\":\"ja\"}）",
            params.to_json(),
            2,
        ),
    ];
    settings.open(Form::Role, companion.id.clone(), specs, gpui, cx);
}

fn embedding_preset<'a>(
    presets: &'a [w::ProviderPreset],
    connection: &w::Connection,
) -> Option<&'a w::ProviderPreset> {
    presets.iter().find(|preset| {
        preset.roles.contains(&Role::Embedding.into())
            && preset.kind == connection.kind
            && preset.plugin_id == connection.plugin_id
            && preset.provider == connection.provider
            && preset.adapter == connection.adapter
            && preset.endpoint.trim_end_matches('/') == connection.endpoint.trim_end_matches('/')
    })
}

pub(super) fn model_dimensions(
    presets: &[w::ProviderPreset],
    connection: &w::Connection,
    model: &str,
) -> u32 {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    embedding_preset(presets, connection)
        .and_then(|p| p.model_embedding_dimensions.get(&name))
        .copied()
        .unwrap_or_default()
}

fn dimensions_text(dimensions: u32) -> String {
    if dimensions == 0 {
        String::new()
    } else {
        dimensions.to_string()
    }
}

/// The name each effort shows, 「既定」 included, lowest first.
const EFFORT_LABELS: &[(w::ReasoningEffort, &str)] = &[
    (w::ReasoningEffort::Unspecified, "既定"),
    (w::ReasoningEffort::Off, "オフ"),
    (w::ReasoningEffort::Minimal, "最小"),
    (w::ReasoningEffort::Low, "低"),
    (w::ReasoningEffort::Medium, "中"),
    (w::ReasoningEffort::High, "高"),
    (w::ReasoningEffort::Xhigh, "特高"),
    (w::ReasoningEffort::Max, "最大"),
];

/// The name one effort shows in the picker.
fn effort_label(effort: w::ReasoningEffort) -> &'static str {
    EFFORT_LABELS
        .iter()
        .find(|(known, _)| *known == effort)
        .map_or("既定", |(_, label)| *label)
}

/// The picker value of one effort, the level's own number.
fn effort_key(effort: w::ReasoningEffort) -> String {
    (effort as i32).to_string()
}

/// The effort one picker value names.
fn effort_of(key: &str) -> w::ReasoningEffort {
    let value = key.parse::<i32>().unwrap_or_default();
    EFFORT_LABELS
        .iter()
        .find(|(effort, _)| *effort as i32 == value)
        .map_or(w::ReasoningEffort::Unspecified, |(effort, _)| *effort)
}

/// The options of the effort picker: 「既定」 and then the levels the model
/// offers. A role whose calls do not reason, and a model that offers no
/// levels, get no options at all, which hides the picker.
pub(super) fn effort_choices(role: Role, levels: &[w::ReasoningEffort]) -> Vec<Choice> {
    if !role.reasons() || levels.is_empty() {
        return Vec::new();
    }
    std::iter::once(w::ReasoningEffort::Unspecified)
        .chain(levels.iter().copied())
        .map(|effort| Choice {
            value: effort_key(effort),
            label: effort_label(effort).to_owned(),
            detail: None,
        })
        .collect()
}

/// The effort to keep when the model changes: the held one while the new
/// model offers it, and 「既定」 once it does not.
pub(super) fn effort_after_model_change(
    role: Role,
    held: w::ReasoningEffort,
    levels: &[w::ReasoningEffort],
) -> w::ReasoningEffort {
    let offered = held == w::ReasoningEffort::Unspecified || levels.contains(&held);
    if role.reasons() && offered {
        held
    } else {
        w::ReasoningEffort::Unspecified
    }
}

/// The effort a saved selection for `role` carries: the editor's choice for
/// the roles whose calls reason, and none for the rest.
fn saved_effort(role: Role, chosen: w::ReasoningEffort) -> w::ReasoningEffort {
    if role.reasons() {
        chosen
    } else {
        w::ReasoningEffort::Unspecified
    }
}

/// The selection the open editor saves: the editor's effort and width over
/// the other settings written as JSON, or `None` when that JSON cannot be read.
pub(super) fn selection(
    role: Role,
    connection_id: String,
    model: String,
    dimensions: u32,
    effort: w::ReasoningEffort,
    params: &str,
) -> Option<w::ModelSelection> {
    let mut params = w::ModelParams::parse(params).ok()?;
    params.set_effort(saved_effort(role, effort));
    params.dimensions = (dimensions != 0).then_some(dimensions);
    Some(w::ModelSelection {
        role: role.into(),
        connection_id,
        model,
        params_json: params.to_json(),
        ..Default::default()
    })
}

/// How deeply each call of the role reasons, over the levels the chosen model
/// offers.
fn effort_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> Option<AnyElement> {
    let choices = effort_choices(settings.role, settings.effort_levels(cx));
    if choices.is_empty() {
        return None;
    }
    let select = widgets::deferred_value(cx, |window, value: &String, _, cx| {
        window.editor().reasoning_effort = effort_of(value);
        cx.notify();
    });
    Some(widgets::labeled_field(
        "推論の深さ",
        Picker {
            id: "role-effort",
            selected: effort_key(settings.reasoning_effort),
            placeholder: "推論の深さを選ぶ",
            choices,
            on_select: select,
        },
        theme,
    ))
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

/// The receiver, the model and its width, without the save buttons.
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
            settings.reasoning_effort = w::ReasoningEffort::Unspecified;
            settings.connection = connection;
            cx.notify();
        }
    });
    let dimensions = (settings.role == Role::Embedding).then(|| {
        widgets::labeled_field(
            "次元数（埋め込み）",
            settings
                .fields
                .get(1)
                .map_or_else(|| div().into_any_element(), |(_, field)| field.render()),
            &theme,
        )
    });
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
        .children(effort_picker(settings, &theme, cx))
        .children(dimensions)
        .child(connection_tools(settings, &theme, cx))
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

/// The model ID field plus the shared searchable picker over the fetched list.
fn model_picker(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let field = settings
        .fields
        .first()
        .map_or_else(|| div().into_any_element(), |(_, field)| field.render());
    let choices: Vec<Choice> = settings.models_for(&settings.connection.id);
    let mut block = div()
        .w_full()
        .v_flex()
        .gap(px(6.))
        .child(widgets::labeled_field("モデル ID", field, theme));
    if choices.is_empty() {
        return block
            .child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child("モデル ID を入力するか、下のボタンで候補を取得してください。"),
            )
            .into_any_element();
    }
    let selected = settings
        .fields
        .first()
        .map_or_else(String::new, |(_, field)| field.text(cx));
    let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
        let editor = window.editor();
        editor.set_field_value(0, value.clone(), gpui, cx);
        let width = model_dimensions(&editor.presets, &editor.connection, value);
        if editor.role == Role::Embedding && width > 0 {
            editor.set_field_value(1, dimensions_text(width), gpui, cx);
        }
        editor.sync_effort(cx);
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

/// The fetch button and, for embeddings, the width the engine defaults to.
fn connection_tools(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let id = settings.connection.id.clone();
    let role = settings.role;
    let enabled = !id.is_empty();
    let hint = (settings.role == Role::Embedding)
        .then(|| embedding_preset(&settings.presets, &settings.connection))
        .flatten()
        .map(|p| p.embedding_dimensions)
        .filter(|&width| width > 0);
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .when_some(hint, |row, width| {
            row.child(
                div()
                    .text_xs()
                    .text_color(theme.ink_muted)
                    .child(format!("この接続の既定次元数は {width} です。")),
            )
        })
        .child(widgets::action_button(
            "role-fetch-models",
            "モデル一覧を取得",
            ButtonStyle::new(Tone::Ghost)
                .icon(Icon::RefreshCw)
                .enabled(enabled),
            cx,
            move |window, _, cx| window.apply_settings(Action::Models(id.clone(), role), cx),
        ))
        .into_any_element()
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

    #[test]
    fn compatible_servers_only_inherit_dimensions_for_their_own_endpoint() {
        let presets = [w::ProviderPreset {
            kind: w::ProviderKind::Model.into(),
            adapter: "openai-compatible".into(),
            endpoint: "https://provider.example/v1".into(),
            roles: vec![Role::Embedding.into()],
            ..Default::default()
        }];
        let mut connection = w::Connection {
            kind: w::ProviderKind::Model.into(),
            adapter: "openai-compatible".into(),
            endpoint: "http://localhost:11434/v1".into(),
            ..Default::default()
        };
        assert!(embedding_preset(&presets, &connection).is_none());
        connection.endpoint = "https://provider.example/v1/".into();
        assert!(embedding_preset(&presets, &connection).is_some());
    }

    #[test]
    fn embedding_defaults_and_model_widths_come_from_the_selected_host_adapter() {
        let presets = [w::ProviderPreset {
            adapter: "host-adapter".into(),
            roles: vec![Role::Embedding.into()],
            embedding_dimensions: 128,
            model_embedding_dimensions: [("model".into(), 384)].into_iter().collect(),
            ..Default::default()
        }];
        let configured = w::Connection {
            adapter: "host-adapter".into(),
            ..Default::default()
        };
        assert_eq!(
            embedding_preset(&presets, &configured)
                .unwrap()
                .embedding_dimensions,
            128
        );
        assert_eq!(model_dimensions(&presets, &configured, "vendor/MODEL"), 384);
        assert_eq!(
            model_dimensions(&presets, &w::Connection::default(), "vendor/MODEL"),
            0
        );
        assert_eq!(model_dimensions(&presets, &configured, "unknown"), 0);
    }

    /// A model that offers no levels gets no picker, and one that offers them
    /// gets 「既定」 above them.
    #[test]
    fn the_effort_picker_shows_only_the_levels_the_model_offers() {
        assert!(effort_choices(Role::Dialogue, &[]).is_empty());
        let levels = [
            w::ReasoningEffort::Off,
            w::ReasoningEffort::Low,
            w::ReasoningEffort::High,
        ];
        let choices = effort_choices(Role::Dialogue, &levels);
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.label.as_str())
                .collect::<Vec<_>>(),
            ["既定", "オフ", "低", "高"]
        );
        // Picking one and reading it back names the same effort.
        for (index, choice) in choices.iter().enumerate() {
            let expected = std::iter::once(w::ReasoningEffort::Unspecified)
                .chain(levels.iter().copied())
                .nth(index);
            assert_eq!(effort_of(&choice.value), expected.unwrap());
        }
    }

    /// The picker is not offered at all for a call that cannot reason.
    #[test]
    fn only_the_roles_that_reason_show_the_effort_picker() {
        for role in Role::ASSIGNABLE.iter().copied() {
            let reasons = role.kind() == Some(w::ModelKind::Language);
            assert_eq!(role.reasons(), reasons, "{role:?}");
            assert_eq!(
                effort_choices(role, &[w::ReasoningEffort::High]).is_empty(),
                !reasons,
                "{role:?}"
            );
        }
        // The quick reply reasons, so a model in it offers the picker too.
        assert!(!effort_choices(Role::QuickReply, &[w::ReasoningEffort::High]).is_empty());
    }

    /// A model change keeps the effort the new model still offers and drops it
    /// back to 「既定」 once it does not.
    #[test]
    fn a_model_change_keeps_only_an_effort_the_new_model_offers() {
        let levels = [
            w::ReasoningEffort::Low,
            w::ReasoningEffort::High,
            w::ReasoningEffort::Max,
        ];
        assert_eq!(
            effort_after_model_change(Role::Dialogue, w::ReasoningEffort::High, &levels),
            w::ReasoningEffort::High
        );
        assert_eq!(
            effort_after_model_change(Role::Dialogue, w::ReasoningEffort::Unspecified, &levels),
            w::ReasoningEffort::Unspecified
        );
        assert_eq!(
            effort_after_model_change(Role::Dialogue, w::ReasoningEffort::Minimal, &levels),
            w::ReasoningEffort::Unspecified
        );
        // A model that lists nothing offers nothing to keep.
        assert_eq!(
            effort_after_model_change(Role::Dialogue, w::ReasoningEffort::High, &[]),
            w::ReasoningEffort::Unspecified
        );
    }

    /// The editor's effort and width reach the selection it saves over the
    /// settings written as JSON, and JSON that cannot be read saves nothing.
    #[test]
    fn the_saved_selection_carries_the_editors_effort() {
        let saved = selection(
            Role::Dialogue,
            "connection".into(),
            "model".into(),
            0,
            w::ReasoningEffort::High,
            r#"{"image_input":true}"#,
        )
        .expect("selection");
        assert_eq!(saved.role.as_known(), Some(Role::Dialogue));
        assert_eq!(saved.connection_id, "connection");
        assert_eq!(saved.model, "model");
        let params = w::ModelParams::of(&saved);
        assert_eq!(params.effort(), w::ReasoningEffort::High);
        assert_eq!(params.image_input, Some(true));
        // A role whose call does not reason saves no effort, whatever the
        // editor still holds from the role it showed before.
        let embedding = selection(
            Role::Embedding,
            "connection".into(),
            "model".into(),
            384,
            w::ReasoningEffort::High,
            "",
        )
        .expect("selection");
        let params = w::ModelParams::of(&embedding);
        assert_eq!(params.effort(), w::ReasoningEffort::Unspecified);
        assert_eq!(params.dimensions(), 384);
        assert!(
            selection(
                Role::Dialogue,
                String::new(),
                String::new(),
                0,
                w::ReasoningEffort::Unspecified,
                "{"
            )
            .is_none()
        );
    }
}
