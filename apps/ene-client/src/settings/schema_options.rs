//! The explicit Google Agent Platform options block.
//!
//! That adapter's `options_json` is exactly `project_id` plus `location`, and
//! the host denies unknown keys, so the studio edits the two values directly and
//! only falls back to raw JSON when the user asks for it.

use super::*;

/// Field index of the `project_id` input, appended after the provider fields.
pub(super) const PROJECT: usize = provider_form::SCHEMA_PROJECT;
/// Field index of the `location` input.
pub(super) const LOCATION: usize = provider_form::SCHEMA_LOCATION;
/// The location the publisher falls back to.
pub(super) const DEFAULT_LOCATION: &str = "global";

/// Whether an adapter names the Google Agent Platform.
pub(super) fn is_agent_platform(adapter: &str) -> bool {
    adapter.trim() == ene_domain::agent_platform::ADAPTER
}

/// Reads `project_id` and `location` out of an options block, tolerating junk.
pub(super) fn parse(options_json: &str) -> (String, String) {
    let value: Option<serde_json::Value> = serde_json::from_str(options_json).ok();
    let project = value
        .as_ref()
        .and_then(|value| value.get("project_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let location = value
        .as_ref()
        .and_then(|value| value.get("location"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_LOCATION)
        .to_owned();
    (project, location)
}

/// Writes the options block back as the two keys the publisher accepts.
pub(super) fn compose(project: &str, location: &str) -> String {
    let project = project.trim();
    let location = location.trim();
    let location = if location.is_empty() {
        DEFAULT_LOCATION
    } else {
        location
    };
    let mut object = serde_json::Map::new();
    if !project.is_empty() {
        object.insert("project_id".into(), serde_json::Value::from(project));
    }
    object.insert("location".into(), serde_json::Value::from(location));
    serde_json::Value::Object(object).to_string()
}

/// The two inputs the provider form appends for this adapter.
pub(super) fn specs(options_json: &str) -> [FieldSpec; 2] {
    let (project, location) = parse(options_json);
    [
        FieldSpec::line("GCP プロジェクト ID", project),
        FieldSpec::line("リージョン（location）", location),
    ]
}

/// Draws the explicit block and the raw-JSON fallback for one connection.
pub(super) fn render(settings: &Settings, theme: &Theme, cx: &Context<Window>) -> AnyElement {
    let raw = settings.schema_raw;
    let toggle = widgets::disclosure_row(
        "schema-raw-toggle",
        if raw {
            "入力欄に戻す"
        } else {
            "生のJSONを編集"
        },
        raw,
        theme,
        widgets::deferred(cx, |window, _, cx| {
            let settings = window.editor();
            settings.schema_raw = !settings.schema_raw;
            cx.notify();
        }),
    );
    let mut block = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .w_full()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("Google Agent Platform はプロジェクトとリージョンで接続先を決めます。"),
        )
        .when(!raw, |block| {
            block
                .child(forms::plain_field(settings, PROJECT))
                .child(forms::plain_field(settings, LOCATION))
        })
        .when(raw, |block| {
            block.child(forms::plain_field(settings, provider_form::OPTIONS_JSON))
        })
        .child(toggle);
    if raw {
        block = block.child(
            div()
                .w_full()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("project_id と location 以外のキーはホストが拒否します。"),
        );
    }
    block.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composing_keeps_only_the_two_keys_the_publisher_reads() {
        let options = compose(" my-project ", "");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&options).expect("valid json"),
            serde_json::json!({ "project_id": "my-project", "location": "global" })
        );
    }

    #[test]
    fn parsing_defaults_the_location_and_tolerates_junk() {
        assert_eq!(
            parse(r#"{"project_id":"p","location":"us"}"#),
            ("p".to_owned(), "us".to_owned())
        );
        assert_eq!(parse("not json"), (String::new(), "global".to_owned()));
        assert_eq!(parse(""), (String::new(), "global".to_owned()));
    }

    #[test]
    fn an_empty_project_drops_the_key_instead_of_writing_an_empty_string() {
        let options = compose("", "eu");
        let value: serde_json::Value = serde_json::from_str(&options).expect("valid json");
        assert!(value.get("project_id").is_none());
        assert_eq!(value["location"], serde_json::json!("eu"));
    }
}
