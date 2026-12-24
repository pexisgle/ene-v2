//! What a person answers to the settings the host declares.
//!
//! The host describes every setting it reads as a `SettingField`: what it is
//! called, the kind of answer it takes, and what stands while nobody answered
//! it. It also checks the answers, so nothing about a kind is decided here.

use ene_rpc as w;

/// The settings of one thing: the answers saved with it, and what the host
/// declares for it.
#[derive(Default)]
pub(super) struct Declared {
    answers: w::SettingValues,
    /// Unset until the host has described them.
    pub(super) fields: Option<Vec<w::SettingField>>,
}

impl Declared {
    /// The settings of a thing saved with `answers`.
    pub(super) fn of(answers: w::SettingValues, fields: Option<Vec<w::SettingField>>) -> Self {
        Self { answers, fields }
    }

    /// The answer to the setting `key`, empty while nobody gave one.
    pub(super) fn answer(&mut self, key: &str) -> &mut String {
        self.answers.entry(key.to_owned()).or_default()
    }

    /// What to save: the answers to what the host declares, without the ones that
    /// only repeat a default. Until it has declared anything, all stay as saved.
    pub(super) fn values(&self) -> w::SettingValues {
        let Some(fields) = &self.fields else {
            return self.answers.clone();
        };
        let answered = |field: &w::SettingField| {
            let answer = self.answers.get(&field.key)?;
            let says = !answer.is_empty() && *answer != field.default_value;
            // A choice another model offered is no answer here.
            let offered = field.choices.is_empty()
                || field.choices.iter().any(|choice| choice.value == *answer);
            (says && offered).then(|| (field.key.clone(), answer.clone()))
        };
        fields.iter().filter_map(answered).collect()
    }
}

/// What a field says of itself: what it is for, and the numbers it takes.
pub(super) fn note(field: &w::SettingField) -> String {
    let range = field.range.as_option();
    let range = range.map(|range| format!("{}〜{} の数を入力します。", range.min, range.max));
    let said = [Some(field.description.clone()), range];
    said.into_iter().flatten().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, default: &str, choices: &[&str]) -> w::SettingField {
        let choice = |value: &&str| w::SettingChoice {
            value: (*value).into(),
            ..Default::default()
        };
        w::SettingField {
            key: key.into(),
            default_value: default.into(),
            choices: choices.iter().map(choice).collect(),
            ..Default::default()
        }
    }

    fn answers(said: &[(&str, &str)]) -> w::SettingValues {
        let said = said
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()));
        said.collect()
    }

    /// A form sends what a person changed and nothing else: a value left at the
    /// default is the default the host would use anyway.
    #[test]
    fn only_what_differs_from_the_declaration_is_saved() {
        let fields = vec![
            field("path", "/asr", &[]),
            field("api", "chat", &["chat", "responses"]),
        ];
        for (said, saved) in [
            (answers(&[("path", "/asr"), ("api", "")]), answers(&[])),
            (
                answers(&[("api", "responses")]),
                answers(&[("api", "responses")]),
            ),
            // Neither a choice nor a setting of something else is kept.
            (answers(&[("api", "soap"), ("speed", "2")]), answers(&[])),
        ] {
            let declared = Declared::of(said, Some(fields.clone()));
            assert_eq!(declared.values(), saved);
        }
    }

    /// The host may be slow to describe a thing, and saving it meanwhile loses
    /// nothing.
    #[test]
    fn what_the_host_has_not_described_stays_as_it_was_saved() {
        let saved = answers(&[("speed", "2")]);
        assert_eq!(Declared::of(saved.clone(), None).values(), saved);
    }

    #[test]
    fn a_number_says_what_it_may_be() {
        let range = w::NumberRange {
            min: 0.5,
            max: 2.0,
            ..Default::default()
        };
        let speed = w::SettingField {
            description: "話す速さ。".into(),
            range: Some(range).into(),
            ..Default::default()
        };
        assert_eq!(note(&speed), "話す速さ。 0.5〜2 の数を入力します。");
        assert_eq!(note(&field("path", "", &[])), "");
    }
}
