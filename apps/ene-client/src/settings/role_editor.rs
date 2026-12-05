//! The inline role assignment editor under the eight-role table.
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
    let dimensions = assigned.as_ref().map_or_else(
        || embedding_preset(&settings.presets, &connection).map_or(0, |p| p.embedding_dimensions),
        |selection| selection.dimensions,
    );
    settings.role = role;
    settings.connection = connection;
    settings.companion = companion.clone();
    let specs = [
        FieldSpec::line("モデル ID", model),
        FieldSpec::line("次元数（埋め込みのみ）", dimensions_text(dimensions)),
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

pub(super) fn render(settings: &Settings, cx: &Context<Window>) -> AnyElement {
    div()
        .w_full()
        .v_flex()
        .gap(px(10.))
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
                    window.apply_settings(
                        Action::PutCompanion(w::CompanionChange {
                            companion: Some(companion.clone()).into(),
                            ..Default::default()
                        }),
                        cx,
                    );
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
}
