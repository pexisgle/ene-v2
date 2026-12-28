//! Settings declared once as [`SettingField`]s: the same declaration drives the
//! settings UI, the saved-value validation and the default resolution, for
//! provider connections, model assignments, voices and host plugins alike.

use crate::types::LocalizedText;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

/// One allowed value of a `choice` setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SettingChoice {
    pub value: String,
    pub label: LocalizedText,
    #[serde(default)]
    pub description: Option<LocalizedText>,
}

/// The shape of a setting's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
        SettingField {
            key: key.to_owned(),
            label: LocalizedText::Plain(key.to_owned()),
            description: None,
            kind,
            required: false,
            choices: Vec::new(),
            default_value: None,
            fields: Vec::new(),
            item_fields: Vec::new(),
        }
    }

    fn values(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn required_and_typed_values_are_checked() {
        let mut name = field("name", SettingType::Text);
        name.required = true;
        let fields = [
            name,
            field("count", SettingType::Number),
            field("on", SettingType::Boolean),
        ];
        assert!(
            validate_settings(
                &fields,
                &values(&json!({"name": "x", "count": 1, "on": true})),
                true
            )
            .is_ok()
        );
        assert!(validate_settings(&fields, &values(&json!({"count": 1})), true).is_err());
        assert!(validate_settings(&fields, &values(&json!({"name": 1})), true).is_err());
        assert!(
            validate_settings(
                &fields,
                &values(&json!({"name": "x", "count": "many"})),
                true
            )
            .is_err()
        );
        // An absent optional field and an explicit null are both fine.
        assert!(
            validate_settings(&fields, &values(&json!({"name": "x", "count": null})), true).is_ok()
        );
    }

    #[test]
    fn choices_must_be_declared() {
        let mut mode = field("mode", SettingType::Choice);
        mode.choices = vec![
            SettingChoice {
                value: "auto".to_owned(),
                label: LocalizedText::Plain("Auto".to_owned()),
                description: None,
            },
            SettingChoice {
                value: "careful".to_owned(),
                label: LocalizedText::Plain("Careful".to_owned()),
                description: None,
            },
        ];
        let fields = [mode];
        assert!(validate_settings(&fields, &values(&json!({"mode": "auto"})), true).is_ok());
        let error = validate_settings(&fields, &values(&json!({"mode": "wild"})), true)
            .expect_err("undeclared choice must fail");
        assert_eq!(error.path, "mode");
    }

    #[test]
    fn unknown_keys_are_rejected_only_when_asked() {
        let fields = [field("a", SettingType::Text)];
        let given = values(&json!({"a": "x", "b": "y"}));
        assert!(validate_settings(&fields, &given, true).is_err());
        assert!(validate_settings(&fields, &given, false).is_ok());
    }

    #[test]
    fn objects_and_lists_validate_their_rows() {
        let mut rule = field("pattern", SettingType::Text);
        rule.required = true;
        let mut rules = field("rules", SettingType::List);
        rules.item_fields = vec![rule, field("note", SettingType::Text)];
        let mut options = field("options", SettingType::Object);
        options.fields = vec![field("depth", SettingType::Number)];
        let fields = [rules, options];

        let good = values(&json!({
            "rules": [{"pattern": "git *", "note": "ok"}],
            "options": {"depth": 3}
        }));
        assert!(validate_settings(&fields, &good, true).is_ok());

        let bad_row = values(&json!({"rules": [{"note": "no pattern"}]}));
        let error =
            validate_settings(&fields, &bad_row, true).expect_err("missing nested required");
        assert_eq!(error.path, "rules[0].pattern");

        let bad_nested = values(&json!({"options": {"depth": "deep"}}));
        assert!(validate_settings(&fields, &bad_nested, true).is_err());

        let extra_key = values(&json!({"options": {"depth": 3, "extra": 1}}));
        assert!(validate_settings(&fields, &extra_key, true).is_err());
        assert!(validate_settings(&fields, &extra_key, false).is_ok());

        let not_a_row = values(&json!({"rules": ["git *"]}));
        assert!(validate_settings(&fields, &not_a_row, true).is_err());
    }
}
