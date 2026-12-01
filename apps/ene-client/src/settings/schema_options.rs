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
pub(super) use ene_domain::agent_platform::Options;

/// Whether an adapter names the Google Agent Platform.
pub(super) fn is_agent_platform(adapter: &str) -> bool {
    adapter.trim() == ene_domain::agent_platform::ADAPTER
}

pub(super) fn compose(project: &str, location: &str) -> String {
    serde_json::json!(Options {
        project_id: project.trim().to_owned(),
        location: location.trim().to_owned(),
    })
    .to_string()
}

/// The two inputs the provider form appends for this adapter.
pub(super) fn specs(options_json: &str) -> [FieldSpec; 2] {
    let Options {
        project_id: project,
        location,
    } = Options::parse(options_json).unwrap_or_default();
    [
        FieldSpec::line("GCP プロジェクト ID", project),
        FieldSpec::line("リージョン（プロジェクト指定時の既定は global）", location),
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
        widgets::deferred(cx, |window, gpui, cx| {
            let settings = window.editor();
            let raw = provider_form::OPTIONS_JSON;
            if settings.schema_raw {
                let Some(options) = Options::parse(&settings.fields[raw].1.text(cx)) else {
                    settings.form_error =
                        Some("project_id と location には文字列を指定してください。");
                    cx.notify();
                    return;
                };
                settings.set_field_value(PROJECT, options.project_id, gpui, cx);
                settings.set_field_value(LOCATION, options.location, gpui, cx);
            } else {
                let json = compose(
                    &settings.fields[PROJECT].1.text(cx),
                    &settings.fields[LOCATION].1.text(cx),
                );
                settings.set_field_value(raw, json, gpui, cx);
            }
            settings.form_error = None;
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
            serde_json::json!({ "project_id": "my-project" })
        );
    }

    #[test]
    fn express_and_raw_options_round_trip() {
        let options = Options::parse(&compose("", "")).unwrap();
        assert!(
            ene_domain::agent_platform::publisher(
                ene_domain::agent_platform::ENDPOINT,
                &options.project_id,
                &options.location
            )
            .is_ok()
        );
        let options = Options::parse(&compose("edited", "us")).unwrap();
        assert_eq!(
            (options.project_id.as_str(), options.location.as_str()),
            ("edited", "us")
        );
        for invalid in ["not json", "[]", r#"{"extra":0}"#, r#"{"location":3}"#] {
            assert!(Options::parse(invalid).is_none());
        }
    }

    #[test]
    fn an_empty_project_drops_the_key_instead_of_writing_an_empty_string() {
        let options = compose("", "eu");
        let value: serde_json::Value = serde_json::from_str(&options).expect("valid json");
        assert!(value.get("project_id").is_none());
        assert_eq!(value["location"], serde_json::json!("eu"));
    }
}
