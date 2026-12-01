//! The inline role assignment editor under the eight-role table.
//!
//! Picking a role opens it here rather than in a modal: the connection pills
//! choose the receiver, the shared searchable picker chooses the model, and an
//! embedding assignment also carries its vector width.

use super::*;
use crate::ui::widgets::ButtonStyle;

/// Opens the editor on one role of one companion, prefilled from its assignment.
pub(super) fn open(
    window: &mut Window,
    companion: &w::Companion,
    role: Role,
    gpui: &mut GpuiWindow,
    cx: &mut Context<Window>,
) {
    let settings = window.editor();
    let assigned = companion
        .models
        .iter()
        .find(|selection| selection.role == role)
        .cloned();
    let connection = assigned
        .as_ref()
        .and_then(|selection| {
            settings
                .data
                .connections
                .iter()
                .find(|connection| connection.id == selection.connection_id)
        })
        .or_else(|| {
            settings
                .data
                .connections
                .iter()
                .find(|connection| connection.enabled)
        })
        .cloned()
        .unwrap_or_default();
    let model = assigned
        .as_ref()
        .map_or_else(String::new, |selection| selection.model.clone());
    let dimensions = assigned.as_ref().map_or_else(
        || {
            embedding_preset(&settings.presets, &connection.adapter)
                .map_or(0, |p| p.embedding_dimensions)
        },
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
    adapter: &str,
) -> Option<&'a w::ProviderPreset> {
    presets
        .iter()
        .find(|p| p.adapter == adapter && p.roles.contains(&Role::Embedding.into()))
}

pub(super) fn model_dimensions(presets: &[w::ProviderPreset], adapter: &str, model: &str) -> u32 {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    embedding_preset(presets, adapter)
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
    let theme = Theme::strawberry_milk();
    let connections = settings
        .data
        .connections
        .iter()
        .filter(|connection| connection.enabled && connection.kind != w::ProviderKind::Search);
    let selected = settings.connection.id.clone();
    let pills = connections.map(|connection| {
        let id = connection.id.clone();
        widgets::action_button(
            format!("role-connection-{id}"),
            connection.name.clone(),
            ButtonStyle::new(if selected == id {
                Tone::Mint
            } else {
                Tone::Ghost
            })
            .icon(Icon::Plug),
            cx,
            move |window, _, cx| {
                let target = window
                    .editor()
                    .data
                    .connections
                    .iter()
                    .find(|connection| connection.id == id)
                    .cloned();
                if let Some(connection) = target {
                    window.editor().connection = connection;
                }
                cx.notify();
            },
        )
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
        .child(
            div()
                .w_full()
                .v_flex()
                .gap(px(4.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink_muted)
                        .child("接続先"),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(pills),
                ),
        )
        .child(model_picker(settings, &theme, cx))
        .children(dimensions)
        .child(connection_tools(settings, &theme, cx))
        .child(forms::footer(Form::Role, cx))
        .into_any_element()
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
                    .child("先に接続からモデル一覧を取得してください。"),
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
        let width = model_dimensions(&editor.presets, &editor.connection.adapter, value);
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
    let enabled = !id.is_empty();
    let hint = embedding_preset(&settings.presets, &settings.connection.adapter)
        .map_or(0, |p| p.embedding_dimensions);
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
                .child(if hint == 0 {
                    "用途に合うモデルを選ぶと、この接続のモデルだけが候補になります。".to_owned()
                } else {
                    format!("この接続の既定次元数は {hint} です。")
                }),
        )
        .child(widgets::action_button(
            "role-fetch-models",
            "モデル一覧を取得",
            ButtonStyle::new(Tone::Ghost)
                .icon(Icon::RefreshCw)
                .enabled(enabled),
            cx,
            move |window, _, cx| {
                if id.is_empty() {
                    return;
                }
                window.apply_settings(Action::Models(id.clone()), cx);
            },
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_defaults_and_model_widths_come_from_the_selected_host_adapter() {
        let presets = [w::ProviderPreset {
            adapter: "host-adapter".into(),
            roles: vec![Role::Embedding.into()],
            embedding_dimensions: 128,
            model_embedding_dimensions: [("model".into(), 384)].into_iter().collect(),
            ..Default::default()
        }];
        assert_eq!(
            embedding_preset(&presets, "host-adapter")
                .unwrap()
                .embedding_dimensions,
            128
        );
        assert_eq!(
            model_dimensions(&presets, "host-adapter", "vendor/MODEL"),
            384
        );
        assert_eq!(model_dimensions(&presets, "other", "vendor/MODEL"), 0);
        assert_eq!(model_dimensions(&presets, "host-adapter", "unknown"), 0);
    }
}
