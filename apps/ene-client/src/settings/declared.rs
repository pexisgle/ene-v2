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
            let select = widgets::deferred_value(cx, move |window, value: &String, gpui, cx| {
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
            });
            widgets::labeled_field(
                field.label.clone(),
                Picker {
                    id: format!("{id}-{}", field.key).into(),
                    selected: saved
                        .get(&field.key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&field.default_value)
                        .to_owned(),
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
                    on_select: select,
                },
                theme,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn same_json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).expect("json")
    }

    /// One key of a JSON object text: set as a string or a number, removed,
    /// and refused when the text is not an object.
    #[test]
    fn a_key_is_set_as_a_string_or_number_and_removed() {
        let json = set_key(r#"{"language":"ja"}"#, "api", Some("responses".into())).expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"api":"responses","language":"ja"}"#)
        );
        let json = set_key(&json, "dimensions", Some(serde_json::json!(768))).expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"api":"responses","dimensions":768,"language":"ja"}"#)
        );
        // A removal keeps the rest, and emptying the object empties the text.
        let json = set_key(&json, "api", None).expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"dimensions":768,"language":"ja"}"#)
        );
        assert_eq!(
            set_key(r#"{"api":"responses"}"#, "api", None).as_deref(),
            Some("")
        );
        // Empty text starts an object, and nothing holds nothing.
        assert_eq!(
            set_key("", "api", Some("chat".into())).as_deref(),
            Some(r#"{"api":"chat"}"#)
        );
        assert_eq!(set_key("", "api", None).as_deref(), Some(""));
        // What is not a JSON object cannot be edited.
        assert!(set_key("not json", "api", None).is_none());
        assert!(set_key("[1]", "api", Some("chat".into())).is_none());
    }

    /// A pick writes its value, and the default — or an empty value — leaves
    /// no key behind, because the host reads a missing key as the default.
    #[test]
    fn a_picked_default_leaves_no_key_behind() {
        let field = choice("api", "chat");
        assert_eq!(picked(&field, "responses"), Some("responses".into()));
        assert_eq!(picked(&field, "chat"), None);
        assert_eq!(picked(&field, ""), None);
        assert_eq!(picked(&field, "  chat  "), None);

        let json = set_key(r#"{"path":"/x"}"#, "api", picked(&field, "responses")).expect("json");
        assert_eq!(
            same_json(&json),
            same_json(r#"{"api":"responses","path":"/x"}"#)
        );
        assert_eq!(
            set_key(&json, "api", picked(&field, "chat")).as_deref(),
            Some(r#"{"path":"/x"}"#)
        );
        assert_eq!(
            set_key(r#"{"api":"responses"}"#, "api", picked(&field, "chat")).as_deref(),
            Some("")
        );
    }
}
