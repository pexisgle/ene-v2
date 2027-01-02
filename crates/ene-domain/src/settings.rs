//! Settings declared once as [`SettingField`]s: the same declaration drives the
//! settings UI, the saved-value validation and the default resolution, for
//! provider connections, model assignments, voices and host plugins alike.

use crate::types::LocalizedText;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// One allowed value of a `choice` setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingChoice {
    pub value: String,
    pub label: LocalizedText,
    #[serde(default)]
    pub description: Option<LocalizedText>,
}

/// The shape of a setting's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingType {
    Text,
    Number,
    Boolean,
    Choice,
    Secret,
    Object,
    List,
}

/// One setting a provider, a model use or a plugin declares.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingField {
    pub key: String,
    pub label: LocalizedText,
    #[serde(default)]
    pub description: Option<LocalizedText>,
    #[serde(rename = "type")]
    pub kind: SettingType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub choices: Vec<SettingChoice>,
    #[serde(default)]
    pub default_value: Option<Value>,
    /// The fields of an `object` value.
    #[serde(default)]
    pub fields: Vec<SettingField>,
    /// The fields of each row of a `list` value.
    #[serde(default)]
    pub item_fields: Vec<SettingField>,
}

impl SettingField {
    /// One setting of `kind` labelled `label`, with every other part empty:
    /// optional, no choices, no default and no nested fields.
    pub fn new(key: impl Into<String>, kind: SettingType, label: LocalizedText) -> Self {
        Self {
            key: key.into(),
            label,
            description: None,
            kind,
            required: false,
            choices: Vec::new(),
            default_value: None,
            fields: Vec::new(),
            item_fields: Vec::new(),
        }
    }

    /// The same field, saved as `value` where the person has not chosen.
    pub fn with_default(mut self, value: Value) -> Self {
        self.default_value = Some(value);
        self
    }

    /// The same field, explained to the person under its label.
    pub fn with_description(mut self, description: LocalizedText) -> Self {
        self.description = Some(description);
        self
    }

    /// The same field, offering these values when it is a `choice`.
    pub fn with_choices(mut self, choices: Vec<SettingChoice>) -> Self {
        self.choices = choices;
        self
    }

    /// The same field with these fields on each row of a `list` value.
    pub fn with_item_fields(mut self, item_fields: Vec<SettingField>) -> Self {
        self.item_fields = item_fields;
        self
    }
}

/// One setting value that broke its declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingValidationError {
    /// Where the offending value sits, e.g. `rules[2].pattern`.
    pub path: String,
    /// What is wrong with it.
    pub message: String,
}

impl fmt::Display for SettingValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for SettingValidationError {}

/// Validates `values` against the declared `fields`: required fields present,
/// each value of its declared type, choices among the declared ones, and
/// nested `fields` / `item_fields` recursively. When `reject_unknown` is set,
/// a key no field declares is an error too.
pub fn validate_settings(
    fields: &[SettingField],
    values: &Map<String, Value>,
    reject_unknown: bool,
) -> Result<(), SettingValidationError> {
    validate_fields(fields, values, reject_unknown, "")
}

/// The values a client may see: every saved secret becomes `null`, and an unset
/// one is left out.
pub fn redact_secrets(fields: &[SettingField], values: &Map<String, Value>) -> Map<String, Value> {
    let mut view = values.clone();
    for field in fields {
        match (field.kind, view.get_mut(&field.key)) {
            (SettingType::Secret, Some(value)) if is_set(value) => *value = Value::Null,
            (SettingType::Secret, Some(_)) => {
                view.remove(&field.key);
            }
            (SettingType::Object, Some(Value::Object(inner))) => {
                *inner = redact_secrets(&field.fields, inner);
            }
            (SettingType::List, Some(Value::Array(rows))) => {
                for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                    *row = redact_secrets(&field.item_fields, row);
                }
            }
            _ => {}
        }
    }
    view
}

/// Puts the saved secrets back into values a client sends after it saw them
/// redacted: a missing or `null` secret keeps the saved one, and an empty
/// string removes it.
///
/// A row of a `list` has no identity, so it keeps its secrets only while it is
/// exactly what the client was shown. Guessing could hand them to another row.
pub fn keep_secrets(
    fields: &[SettingField],
    saved: &Map<String, Value>,
    mut given: Map<String, Value>,
) -> Map<String, Value> {
    for field in fields {
        let before = saved.get(&field.key);
        match (field.kind, given.get_mut(&field.key), before) {
            (SettingType::Secret, None | Some(Value::Null), Some(secret)) => {
                given.insert(field.key.clone(), secret.clone());
            }
            (SettingType::Secret, Some(value), _) if !is_set(value) => {
                given.remove(&field.key);
            }
            (SettingType::Object, Some(Value::Object(now)), Some(Value::Object(before))) => {
                *now = keep_secrets(&field.fields, before, std::mem::take(now));
            }
            (SettingType::List, Some(Value::Array(now)), Some(Value::Array(before))) => {
                let mut left: Vec<_> = before.iter().filter_map(Value::as_object).collect();
                for row in now.iter_mut().filter_map(Value::as_object_mut) {
                    let shown =
                        |saved: &&Map<_, _>| redact_secrets(&field.item_fields, saved) == *row;
                    if let Some(index) = left.iter().position(shown) {
                        *row = left.remove(index).clone();
                    }
                }
            }
            _ => {}
        }
    }
    given
}

/// Separates declared `secret` values from a settings map so only redacted
/// placeholders (`null`) ever enter SQLite or JSON records, while the real
/// strings go into the host's `SecretStore` keyed by their dotted path
/// (`"key"`, `"parent.child"`, `"list[0].secret"`).
pub fn split_secrets(
    fields: &[SettingField],
    values: &Map<String, Value>,
) -> (Map<String, Value>, BTreeMap<String, String>) {
    let mut sanitized = values.clone();
    let mut secrets = BTreeMap::new();
    split_secrets_at(fields, &mut sanitized, &mut secrets, "");
    (sanitized, secrets)
}

fn split_secrets_at(
    fields: &[SettingField],
    values: &mut Map<String, Value>,
    secrets: &mut BTreeMap<String, String>,
    prefix: &str,
) {
    for field in fields {
        let path = join(prefix, &field.key);
        match (field.kind, values.get_mut(&field.key)) {
            (SettingType::Secret, Some(value)) => {
                if let Some(secret) = value.as_str().filter(|s| !s.is_empty()) {
                    secrets.insert(path, secret.to_owned());
                    *value = Value::Null;
                } else {
                    values.remove(&field.key);
                }
            }
            (SettingType::Object, Some(Value::Object(inner))) => {
                split_secrets_at(&field.fields, inner, secrets, &path);
            }
            (SettingType::List, Some(Value::Array(rows))) => {
                for (index, row) in rows.iter_mut().enumerate() {
                    if let Some(map) = row.as_object_mut() {
                        split_secrets_at(
                            &field.item_fields,
                            map,
                            secrets,
                            &format!("{path}[{index}]"),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// Restores secrets previously extracted with [`split_secrets`] back into a
/// sanitized settings map for runtime plugin initialization or `keep_secrets`.
pub fn merge_secrets(
    fields: &[SettingField],
    sanitized: &Map<String, Value>,
    secrets: &BTreeMap<String, String>,
) -> Map<String, Value> {
    let mut merged = sanitized.clone();
    merge_secrets_at(fields, &mut merged, secrets, "");
    merged
}

fn merge_secrets_at(
    fields: &[SettingField],
    values: &mut Map<String, Value>,
    secrets: &BTreeMap<String, String>,
    prefix: &str,
) {
    for field in fields {
        let path = join(prefix, &field.key);
        match field.kind {
            SettingType::Secret => {
                if let Some(secret) = secrets.get(&path) {
                    values.insert(field.key.clone(), Value::String(secret.clone()));
                }
            }
            SettingType::Object => {
                if let Some(Value::Object(inner)) = values.get_mut(&field.key) {
                    merge_secrets_at(&field.fields, inner, secrets, &path);
                }
            }
            SettingType::List => {
                if let Some(Value::Array(rows)) = values.get_mut(&field.key) {
                    for (index, row) in rows.iter_mut().enumerate() {
                        if let Some(map) = row.as_object_mut() {
                            merge_secrets_at(
                                &field.item_fields,
                                map,
                                secrets,
                                &format!("{path}[{index}]"),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Whether a secret holds anything.
fn is_set(value: &Value) -> bool {
    !value.is_null() && value.as_str() != Some("")
}

fn validate_fields(
    fields: &[SettingField],
    values: &Map<String, Value>,
    reject_unknown: bool,
    prefix: &str,
) -> Result<(), SettingValidationError> {
    if reject_unknown {
        for key in values.keys() {
            if !fields.iter().any(|field| field.key == *key) {
                return Err(invalid(&join(prefix, key), "unknown setting"));
            }
        }
    }
    for field in fields {
        validate_field(
            field,
            values.get(&field.key),
            reject_unknown,
            &join(prefix, &field.key),
        )?;
    }
    Ok(())
}

fn validate_field(
    field: &SettingField,
    value: Option<&Value>,
    reject_unknown: bool,
    path: &str,
) -> Result<(), SettingValidationError> {
    match value {
        None | Some(Value::Null) if field.required => {
            Err(invalid(path, "required setting is missing"))
        }
        None | Some(Value::Null) => Ok(()),
        Some(value) => validate_typed(field, value, reject_unknown, path),
    }
}

fn validate_typed(
    field: &SettingField,
    value: &Value,
    reject_unknown: bool,
    path: &str,
) -> Result<(), SettingValidationError> {
    match field.kind {
        SettingType::Text | SettingType::Secret => {
            check(value.is_string(), path, "must be a string")
        }
        SettingType::Number => check(value.is_number(), path, "must be a number"),
        SettingType::Boolean => check(value.is_boolean(), path, "must be a boolean"),
        SettingType::Choice => check(
            value
                .as_str()
                .is_some_and(|v| field.choices.iter().any(|c| c.value == v)),
            path,
            "must be one of the declared choices",
        ),
        SettingType::Object => match value.as_object() {
            Some(map) => validate_fields(&field.fields, map, reject_unknown, path),
            None => Err(invalid(path, "must be an object")),
        },
        SettingType::List => match value.as_array() {
            Some(items) => validate_items(field, items, reject_unknown, path),
            None => Err(invalid(path, "must be a list")),
        },
    }
}

fn validate_items(
    field: &SettingField,
    items: &[Value],
    reject_unknown: bool,
    path: &str,
) -> Result<(), SettingValidationError> {
    for (index, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        match item.as_object() {
            Some(map) => validate_fields(&field.item_fields, map, reject_unknown, &item_path)?,
            None => return Err(invalid(&item_path, "must be an object")),
        }
    }
    Ok(())
}

fn check(ok: bool, path: &str, message: &str) -> Result<(), SettingValidationError> {
    if ok {
        Ok(())
    } else {
        Err(invalid(path, message))
    }
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn invalid(path: &str, message: &str) -> SettingValidationError {
    SettingValidationError {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field(key: &str, kind: SettingType) -> SettingField {
        SettingField::new(key, kind, LocalizedText::Plain(key.to_owned()))
    }

    fn values(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn choice(key: &str) -> SettingField {
        field(key, SettingType::Choice).with_choices(vec![SettingChoice {
            value: "auto".to_owned(),
            label: LocalizedText::Plain("Auto".to_owned()),
            description: None,
        }])
    }

    #[test]
    fn each_setting_type_accepts_its_values_and_nothing_else() {
        let fields = [
            field("text", SettingType::Text),
            field("secret", SettingType::Secret),
            field("count", SettingType::Number),
            field("on", SettingType::Boolean),
            choice("mode"),
        ];
        for (given, ok) in [
            (
                json!({"text": "x", "secret": "s", "count": 1, "on": true, "mode": "auto"}),
                true,
            ),
            (json!({"count": 1.5}), true),
            (json!({"text": 1}), false),
            (json!({"secret": false}), false),
            (json!({"count": "many"}), false),
            (json!({"on": "yes"}), false),
            (json!({"mode": "wild"}), false),
            (json!({"count": null}), true),
        ] {
            assert_eq!(
                validate_settings(&fields, &values(&given), true).is_ok(),
                ok,
                "{given}"
            );
        }
    }

    #[test]
    fn required_and_unknown_settings_are_checked() {
        let mut name = field("name", SettingType::Text);
        name.required = true;
        let fields = [name];
        assert!(validate_settings(&fields, &values(&json!({"name": "x"})), true).is_ok());
        let missing = validate_settings(&fields, &values(&json!({})), true).unwrap_err();
        assert_eq!(missing.path, "name");

        let extra = values(&json!({"name": "x", "b": "y"}));
        assert!(validate_settings(&fields, &extra, true).is_err());
        assert!(validate_settings(&fields, &extra, false).is_ok());
    }

    #[test]
    fn objects_and_lists_validate_their_rows() {
        let mut pattern = field("pattern", SettingType::Text);
        pattern.required = true;
        let rules = field("rules", SettingType::List)
            .with_item_fields(vec![pattern, field("note", SettingType::Text)]);
        let mut options = field("options", SettingType::Object);
        options.fields = vec![field("depth", SettingType::Number)];
        let fields = [rules, options];

        let good = json!({"rules": [{"pattern": "git *"}], "options": {"depth": 3}});
        assert!(validate_settings(&fields, &values(&good), true).is_ok());

        for (given, path) in [
            (
                json!({"rules": [{"note": "no pattern"}]}),
                "rules[0].pattern",
            ),
            (json!({"options": {"depth": "deep"}}), "options.depth"),
            (
                json!({"options": {"depth": 3, "extra": 1}}),
                "options.extra",
            ),
            (json!({"rules": ["git *"]}), "rules[0]"),
        ] {
            let error = validate_settings(&fields, &values(&given), true).unwrap_err();
            assert_eq!(error.path, path, "{given}");
        }
    }

    /// A token at the top, one in an object and one per list row.
    fn secret_fields() -> [SettingField; 3] {
        let mut account = field("account", SettingType::Object);
        account.fields = vec![field("password", SettingType::Secret)];
        let hosts = field("hosts", SettingType::List).with_item_fields(vec![
            field("host", SettingType::Text),
            field("key", SettingType::Secret),
        ]);
        [field("token", SettingType::Secret), account, hosts]
    }

    #[test]
    fn a_redacted_view_carries_no_secret_and_saves_back_unchanged() {
        let fields = secret_fields();
        let saved = values(&json!({
            "token": "t-1",
            "account": {"password": "p-1"},
            "hosts": [{"host": "a", "key": "k-a"}, {"host": "b", "key": "k-b"}]
        }));
        let view = redact_secrets(&fields, &saved);
        assert_eq!(
            Value::Object(view.clone()),
            json!({
                "token": null,
                "account": {"password": null},
                "hosts": [{"host": "a", "key": null}, {"host": "b", "key": null}]
            })
        );
        assert_eq!(keep_secrets(&fields, &saved, view), saved);
    }

    #[test]
    fn a_secret_is_replaced_removed_or_kept_by_what_is_sent() {
        let fields = secret_fields();
        let saved = values(&json!({"token": "t-1"}));
        for (given, expected) in [
            (json!({"token": "t-2"}), json!({"token": "t-2"})),
            (json!({"token": ""}), json!({})),
            (json!({"token": null}), json!({"token": "t-1"})),
            (
                json!({"account": {"user": "y"}}),
                json!({"account": {"user": "y"}, "token": "t-1"}),
            ),
        ] {
            assert_eq!(
                Value::Object(keep_secrets(&fields, &saved, values(&given))),
                expected,
                "{given}"
            );
        }
    }

    #[test]
    fn a_list_row_never_takes_the_secret_of_another_row() {
        let fields = secret_fields();
        let saved = values(&json!({
            "hosts": [{"host": "a", "key": "k-a"}, {"host": "b", "key": "k-b"}]
        }));
        let given = values(&json!({
            "hosts": [{"host": "b", "key": null}, {"host": "c", "key": null}]
        }));
        assert_eq!(
            Value::Object(keep_secrets(&fields, &saved, given)),
            json!({"hosts": [{"host": "b", "key": "k-b"}, {"host": "c", "key": null}]})
        );
    }

    #[test]
    fn split_and_merge_secrets_isolate_nested_and_list_values() {
        let fields = secret_fields();
        let full = values(&json!({
            "token": "sk-top",
            "account": {"password": ""},
            "hosts": [{"host": "a", "key": "k-a"}]
        }));
        let (sanitized, secrets) = split_secrets(&fields, &full);
        assert_eq!(
            Value::Object(sanitized.clone()),
            json!({"token": null, "account": {}, "hosts": [{"host": "a", "key": null}]})
        );
        assert_eq!(secrets.get("token").map(String::as_str), Some("sk-top"));
        assert_eq!(secrets.get("hosts[0].key").map(String::as_str), Some("k-a"));
        assert!(
            !secrets.contains_key("account.password"),
            "an empty secret is not stored"
        );

        let merged = merge_secrets(&fields, &sanitized, &secrets);
        assert_eq!(merged.get("token"), Some(&json!("sk-top")));
        assert_eq!(merged["hosts"][0]["key"], json!("k-a"));
    }
}
