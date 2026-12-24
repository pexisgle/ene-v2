//! The settings the host declares, and the answers it keeps to them.
//!
//! A setting is one `SettingField` of the contract, declared in the file that
//! reads it: its key, its label, and what stands while nobody answered it. An
//! answer is the text saved under that key. A missing or empty answer is the
//! default, and so is one that cannot be read: what is already kept goes on
//! working when a table learns something new about a model.

use crate::error::unfit;
use anyhow::{Result, ensure};
use ene_rpc::{NumberRange, SettingChoice, SettingField, SettingValues, setting_field::Type};
use serde_json::{Map, Value};
use std::ops::RangeInclusive;

/// The most bytes one answer may hold, and the most a voice may carry whole.
pub(crate) const BUDGET: usize = 4_000;

/// A setting the person types, with what stands while nothing is saved.
pub(crate) fn text(key: &str, label: &str, default: &str) -> SettingField {
    kind(key, label, Type::Text, default)
}

/// A setting chosen from `choices`, each a value, the label it is shown under,
/// and what choosing it means.
pub(crate) fn choice(
    key: &str,
    label: &str,
    default: &str,
    choices: &[(&str, &str, &str)],
) -> SettingField {
    SettingField {
        choices: choices
            .iter()
            .map(|(value, label, detail)| SettingChoice {
                value: (*value).into(),
                label: (*label).into(),
                detail: (*detail).into(),
                ..Default::default()
            })
            .collect(),
        ..kind(key, label, Type::Choice, default)
    }
}

/// A number, which the range the thing reading it accepts keeps it inside.
pub(crate) fn number(
    key: &str,
    label: &str,
    default: &str,
    range: RangeInclusive<f64>,
) -> SettingField {
    SettingField {
        range: Some(NumberRange {
            min: *range.start(),
            max: *range.end(),
            ..Default::default()
        })
        .into(),
        ..kind(key, label, Type::Number, default)
    }
}

/// One JSON object, whose fields the thing reading it carries as they are.
pub(crate) fn object(key: &str, label: &str) -> SettingField {
    kind(key, label, Type::Object, "")
}

fn kind(key: &str, label: &str, r#type: Type, default: &str) -> SettingField {
    SettingField {
        key: key.into(),
        label: label.into(),
        r#type: r#type.into(),
        default_value: default.into(),
        ..Default::default()
    }
}

/// Refuses answers the declared settings do not allow: a key no field declares,
/// a choice that is not offered, a number that is none or outside its range, a
/// value that is not one JSON object, and any value longer than [`BUDGET`].
///
/// The refusal names the field by its label, and never what the person typed.
pub(crate) fn check(fields: &[SettingField], values: &SettingValues) -> Result<()> {
    for (key, value) in values {
        let field = fields
            .iter()
            .find(|field| field.key == *key)
            .ok_or_else(|| unfit(format!("no setting is declared as {key}")))?;
        let typed = value.trim();
        if typed.is_empty() {
            continue;
        }
        ensure!(
            value.len() <= BUDGET,
            unfit(format!("{} holds more than {BUDGET} bytes", field.label))
        );
        match field.r#type.as_known() {
            Some(Type::Choice) => ensure!(
                field.choices.iter().any(|choice| choice.value == typed),
                unfit(format!("{} is not one of its choices", field.label))
            ),
            Some(Type::Number) => {
                let number = typed.parse::<f64>().ok().filter(|n| n.is_finite());
                ensure!(
                    number.is_some_and(|number| inside(field, number)),
                    unfit(format!("{} is not a number within its range", field.label))
                );
            }
            Some(Type::Object) => ensure!(
                serde_json::from_str::<Map<String, Value>>(typed).is_ok(),
                unfit(format!("{} is not one JSON object", field.label))
            ),
            _ => {}
        }
    }
    Ok(())
}

/// Whether `number` is one the field accepts, which any finite number is when
/// it declares no range.
fn inside(field: &SettingField, number: f64) -> bool {
    field
        .range
        .as_option()
        .is_none_or(|range| (range.min..=range.max).contains(&number))
}

/// What one thing's declared settings hold, read as the code that reads them
/// asks.
///
/// A key the fields do not declare is answered as nothing at all: a voice or a
/// connection may carry settings the thing here never declared, because it
/// travelled from somewhere that did.
pub(crate) struct Values<'a> {
    fields: &'a [SettingField],
    saved: &'a SettingValues,
}

impl<'a> Values<'a> {
    pub(crate) fn of(fields: &'a [SettingField], saved: &'a SettingValues) -> Self {
        Self { fields, saved }
    }

    /// The text saved under `key`, trimmed, or the default the field declares.
    pub(crate) fn text(&self, key: &str) -> &'a str {
        let Some(field) = self.field(key) else {
            return "";
        };
        match self.saved.get(key).map_or("", |value| value.trim()) {
            "" => field.default_value.trim(),
            saved => saved,
        }
    }

    /// The number saved under `key`, kept inside the range its field declares;
    /// `None` when nothing is saved or what is saved is no number at all.
    pub(crate) fn number(&self, key: &str) -> Option<f64> {
        let field = self.field(key)?;
        let number = self
            .saved
            .get(key)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())?;
        Some(
            field
                .range
                .as_option()
                .map_or(number, |range| number.clamp(range.min, range.max)),
        )
    }

    /// The value saved under `key`, or the default when it is missing or one the
    /// field does not offer; `None` when the field offers neither.
    pub(crate) fn choice(&self, key: &str) -> Option<&'a str> {
        let field = self.field(key)?;
        let offered = |value: &str| field.choices.iter().any(|choice| choice.value == value);
        let saved = self.saved.get(key).map_or("", |value| value.trim());
        let chosen = if offered(saved) {
            saved
        } else {
            field.default_value.trim()
        };
        offered(chosen).then_some(chosen)
    }

    /// Every answer that was saved, by key, as a request carries it. What nobody
    /// answered is left to whoever reads the request.
    pub(crate) fn said(&self) -> Map<String, Value> {
        let answered = |key: &str| {
            self.saved
                .get(key)
                .is_some_and(|value| !value.trim().is_empty())
        };
        self.fields
            .iter()
            .filter(|field| answered(&field.key))
            .filter_map(|field| {
                let key = field.key.as_str();
                let value = match field.r#type.as_known() {
                    Some(Type::Number) => self.number(key)?.into(),
                    Some(Type::Choice) => self.choice(key)?.into(),
                    Some(Type::Object) => self.object(key).into(),
                    _ => self.text(key).into(),
                };
                Some((key.to_owned(), value))
            })
            .collect()
    }

    /// The object saved under `key`; what is not one reads as no fields.
    pub(crate) fn object(&self, key: &str) -> Map<String, Value> {
        self.saved
            .get(key)
            .and_then(|value| serde_json::from_str(value).ok())
            .unwrap_or_default()
    }

    fn field(&self, key: &str) -> Option<&'a SettingField> {
        self.fields.iter().find(|field| field.key == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{answers, refusal};

    fn declared() -> Vec<SettingField> {
        vec![
            text("path", "パス", "/asr"),
            choice(
                "api",
                "API",
                "chat",
                &[("chat", "Chat", ""), ("responses", "Responses", "")],
            ),
            number("speed", "速さ", "1", 0.5..=2.0),
            object("extra_body", "追加の本文"),
        ]
    }

    /// What a refused save tells whoever made it; panics when it is taken.
    fn refused(values: &[(&str, &str)]) -> String {
        refusal(check(&declared(), &answers(values)))
    }

    /// Whether the declared fields take these answers.
    fn accepted(values: &[(&str, &str)]) -> bool {
        check(&declared(), &answers(values)).is_ok()
    }

    #[test]
    fn what_the_fields_declare_is_what_a_save_may_hold() {
        assert!(accepted(&[]));
        // An empty answer is the default, which every kind takes.
        assert!(accepted(&[("speed", "")]));
        assert!(accepted(&[
            ("path", "/asr"),
            ("api", "responses"),
            ("speed", "1.25"),
            ("extra_body", r#"{"seed":1}"#),
        ]));
    }

    #[test]
    fn a_key_no_field_declares_is_refused() {
        let message = refused(&[("engine_path", "x")]);
        assert!(message.contains("engine_path"), "{message}");
    }

    /// A value outside what its field offers is refused by the field's label,
    /// and the answer the person typed never reaches the message.
    #[test]
    fn a_choice_or_a_number_outside_what_is_offered_is_refused() {
        let message = refused(&[("api", "soap")]);
        assert!(message.contains("API"), "{message}");
        assert!(!message.contains("soap"), "{message}");
        for speed in ["fast", "3.0", "NaN", "inf"] {
            let message = refused(&[("speed", speed)]);
            assert!(message.contains("速さ"), "{message}");
            assert!(!message.contains(speed), "{message}");
        }
    }

    #[test]
    fn an_object_that_is_not_one_json_object_is_refused() {
        for body in ["[1]", "not json", r#"{"a":1"#] {
            let message = refused(&[("extra_body", body)]);
            assert!(message.contains("追加の本文"), "{message}");
        }
    }

    #[test]
    fn a_value_longer_than_its_budget_is_refused() {
        let long = "x".repeat(BUDGET + 1);
        let message = refused(&[("path", &long)]);
        assert!(message.contains("パス"), "{message}");
        assert!(accepted(&[("path", &"x".repeat(BUDGET))]));
    }

    /// What was saved is read leniently: a number is kept inside its range, a
    /// choice the field does not offer reads as its default, and text nobody
    /// saved is the declared default.
    #[test]
    fn a_saved_answer_is_read_as_the_field_declares_it() {
        let fields = declared();
        let values = answers(&[("speed", "12"), ("api", "soap")]);
        let read = Values::of(&fields, &values);
        assert_eq!(read.number("speed"), Some(2.0));
        assert_eq!(read.choice("api"), Some("chat"));
        assert_eq!(read.text("path"), "/asr");
        assert_eq!(read.number("dims"), None);
        assert_eq!(read.text("dims"), "");
        // A request carries what was saved, and nothing nobody answered.
        assert_eq!(
            serde_json::Value::Object(read.said()),
            serde_json::json!({"api": "chat", "speed": 2.0})
        );
        let values = answers(&[("speed", "0.1")]);
        assert_eq!(Values::of(&fields, &values).number("speed"), Some(0.5));
        let values = answers(&[("extra_body", r#"{"seed":1}"#)]);
        assert_eq!(
            Values::of(&fields, &values).object("extra_body")["seed"],
            serde_json::json!(1)
        );
        let values = answers(&[("extra_body", "[1]")]);
        assert!(Values::of(&fields, &values).object("extra_body").is_empty());
    }
}
