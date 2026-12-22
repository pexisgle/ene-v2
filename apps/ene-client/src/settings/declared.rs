//! The pickers a host-declared choice setting draws, over the one JSON edit
//! they all make.
//!
//! A host declares settings as `w::SettingField`s; a Choice is drawn as a
//! picker that keeps its value under the field's key in the form's JSON text.
//! The host reads a missing key as the field's default — a model's
//! `reasoning_effort` left unset lets the model's own default stand, and a
//! connection's `api` left unset is Chat Completions, the declared default —
//! so one rule serves every form: a picker shows the default while nothing is
//! saved, and picking the default leaves no key behind.

use super::*;

/// The error a choice picker sets under the form when its JSON cannot be read.
const JSON_ERROR: &str = "設定の JSON をオブジェクトに直してから選んでください。";

/// The JSON object text with `key` set to `value`, or without the key when
/// `value` is `None`: empty text when the object is left empty, and `None`
/// when the text is not a JSON object.
pub(super) fn set_key(json: &str, key: &str, value: Option<serde_json::Value>) -> Option<String> {
    let mut map: serde_json::Map<String, serde_json::Value> = if json.trim().is_empty() {
        serde_json::Map::new()
    } else {
        serde_json::from_str(json).ok()?
    };
    match value {
        Some(value) => map.insert(key.to_owned(), value),
        None => map.remove(key),
    };
    Some(if map.is_empty() {
        String::new()
    } else {
        serde_json::Value::Object(map).to_string()
    })
}

/// The value a pick writes under the field's key: nothing when the default is
/// picked or the value is empty, since the host reads a missing key as the
/// default.
fn picked(field: &w::SettingField, value: &str) -> Option<serde_json::Value> {
    let value = value.trim();
    (!value.is_empty() && value != field.default_value).then(|| value.into())
}

/// The picker of one Choice field, under `id` and showing `selected`, its
/// choices named and detailed as the field declares them.
pub(super) fn choice_picker(
    id: String,
    field: &w::SettingField,
    selected: String,
    cx: &Context<Window>,
    on_select: impl Fn(&mut Window, &String, &mut GpuiWindow, &mut Context<Window>) + 'static,
) -> AnyElement {
    Picker {
        id: id.into(),
        selected,
        placeholder: "選ぶ",
        choices: field
            .choices
            .iter()
            .map(|choice| Choice {
                value: choice.value.clone(),
                label: choice.label.clone(),
                detail: (!choice.detail.is_empty()).then(|| choice.detail.clone()),
            })
            .collect(),
        on_select: widgets::deferred_value(cx, on_select),
    }
    .into_any_element()
}

/// A picker for each Choice field of `declared`, kept under its key in the
/// JSON object text of the form field at `index`.
///
/// The picker ids carry the key, so every picker of a form is unique, and a
/// choice shows its `detail` when it has one. A click writes the pick, or
/// sets the form's error when the JSON cannot be read.
pub(super) fn choice_pickers(
    settings: &Settings,
    declared: &[w::SettingField],
    index: usize,
    id: &str,
    theme: &Theme,
    cx: &Context<Window>,
) -> Vec<AnyElement> {
    let json = settings
        .fields
        .get(index)
        .map_or_else(String::new, |(_, field)| field.text(cx));
    let saved: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
    declared
        .iter()
        .filter(|field| field.r#type == w::setting_field::Type::Choice)
        .map(|field| {
            let key = field.clone();
            let picker = choice_picker(
                format!("{id}-{}", field.key),
                field,
                saved
                    .get(&field.key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&field.default_value)
                    .to_owned(),
                cx,
                move |window, value: &String, gpui, cx| {
                    let editor = window.editor();
                    let json = editor
                        .fields
                        .get(index)
                        .map_or_else(String::new, |(_, field)| field.text(cx));
                    match set_key(&json, &key.key, picked(&key, value)) {
                        Some(json) => {
                            editor.set_field_value(index, json, gpui, cx);
                            editor.form_error = None;
                        }
                        None => editor.form_error = Some(JSON_ERROR),
                    }
                    cx.notify();
                },
            );
            widgets::labeled_field(field.label.clone(), picker, theme)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn choice(key: &str, default: &str) -> w::SettingField {
        w::SettingField {
            key: key.into(),
            label: key.into(),
            r#type: w::setting_field::Type::Choice.into(),
            choices: ["chat", "responses"]
                .iter()
                .map(|value| w::SettingChoice {
                    value: (*value).into(),
                    label: (*value).into(),
                    ..Default::default()
                })
                .collect(),
            default_value: default.into(),
            ..Default::default()
        }
    }

    /// One key of a JSON object text: set as a string or a number, removed,
    /// and refused when the text is not an object.
    #[test]
    fn a_key_is_set_as_a_string_or_number_and_removed() {
        let text = |value: &str| Some(serde_json::Value::from(value));
        for (json, value, out) in [
            (r#"{"a":"x"}"#, text("y"), Some(r#"{"a":"x","b":"y"}"#)),
            (r#"{"a":1}"#, Some(json!(2)), Some(r#"{"a":1,"b":2}"#)),
            // A removal keeps the rest, and emptying the object empties the text.
            (r#"{"a":"x","b":"y"}"#, None, Some(r#"{"a":"x"}"#)),
            (r#"{"b":"y"}"#, None, Some("")),
            // Empty text starts an object, and nothing holds nothing.
            ("", text("y"), Some(r#"{"b":"y"}"#)),
            ("", None, Some("")),
            // What is not a JSON object cannot be edited.
            ("not json", None, None),
            ("[1]", text("y"), None),
        ] {
            let got = set_key(json, "b", value.clone());
            assert_eq!(got.as_deref(), out, "{json} {value:?}");
        }
    }

    /// A pick writes its value, and the default — or an empty value — leaves
    /// no key behind, because the host reads a missing key as the default.
    #[test]
    fn a_picked_default_leaves_no_key_behind() {
        let field = choice("api", "chat");
        let pick = |json: &str, value: &str| set_key(json, "api", picked(&field, value));
        for (json, value, out) in [
            ("", "responses", Some(r#"{"api":"responses"}"#)),
            (
                r#"{"api":"chat"}"#,
                "responses",
                Some(r#"{"api":"responses"}"#),
            ),
            (r#"{"p":1}"#, "chat", Some(r#"{"p":1}"#)),
            (r#"{"api":"responses"}"#, "chat", Some("")),
            (r#"{"api":"responses"}"#, "  chat  ", Some("")),
            (r#"{"api":"responses"}"#, "", Some("")),
        ] {
            assert_eq!(pick(json, value).as_deref(), out, "{value:?}");
        }
    }
}
