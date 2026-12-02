//! Google Agent Platform connection settings shared by the form and host.

pub const ADAPTER: &str = "google-agent-platform";

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub location: String,
}

impl Options {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "" => Some(Self::default()),
            object if object.starts_with('{') => serde_json::from_str(object).ok(),
            _ => None,
        }
    }
}
