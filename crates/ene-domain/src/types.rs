//! The value types shared by the protocol, the plugin ABI, the store and the
//! kernel. Pure data plus the few pure functions that define their meaning.

use crate::expression::ExpressionKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// Who a companion is, as its model is told. Immutable once created.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Profile {
    pub name: String,
    pub persona: String,
    pub speech: String,
    #[serde(default)]
    pub facets: Vec<String>,
    #[serde(default)]
    pub examples: Vec<String>,
    #[serde(default)]
    pub background: Vec<String>,
    #[serde(default)]
    pub expressions: Vec<String>,
}

/// The four basic ways a model is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Language,
    Embedding,
    Stt,
    Tts,
}

/// How much a model call may yield to more urgent ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelPriority {
    Interactive,
    Work,
    Background,
}

/// Which side of a vector space an embedding belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingPurpose {
    Query,
    Document,
}

/// How much a tool call can change or reach out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    ReadOnly,
    Mutating,
    External,
}

impl Risk {
    /// The MCP annotations this risk normalizes to when a tool declares none.
    pub fn default_annotations(self) -> ToolAnnotations {
        match self {
            Self::ReadOnly => ToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: Some(false),
                open_world_hint: Some(false),
            },
            Self::Mutating => ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(false),
                open_world_hint: Some(false),
            },
            Self::External => ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(true),
                open_world_hint: Some(true),
            },
        }
    }
}

/// The MCP-standard hints about what a tool does, carried next to its schema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ToolAnnotations {
    #[serde(
        rename = "readOnlyHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub read_only_hint: Option<bool>,
    #[serde(
        rename = "destructiveHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub destructive_hint: Option<bool>,
    #[serde(
        rename = "openWorldHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    /// The risk the hints imply: read-only, else external, else mutating.
    fn inferred_risk(self) -> Risk {
        if self.read_only_hint == Some(true) {
            Risk::ReadOnly
        } else if self.open_world_hint == Some(true) {
            Risk::External
        } else {
            // `destructive_hint == Some(true)` and no hints both land here.
            Risk::Mutating
        }
    }
}

/// How insistently a stimulus asks for a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Background,
    DropIfBusy,
    Queue,
    Interrupt,
}

impl Urgency {
    /// The comparison rank: `Background` < `DropIfBusy` < `Queue` < `Interrupt`.
    pub fn rank(self) -> u8 {
        match self {
            Self::Background => 0,
            Self::DropIfBusy => 1,
            Self::Queue => 2,
            Self::Interrupt => 3,
        }
    }
}

/// What started a work session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkOrigin {
    User,
    Schedule,
    Proactive,
}

/// Who spoke a stored message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerKind {
    User,
    Companion,
    System,
}

/// The two roles a paired device can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Presence,
    Node,
}

/// One text that may be written per locale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum LocalizedText {
    Plain(String),
    ByLocale(BTreeMap<String, String>),
}

impl LocalizedText {
    /// One text in Japanese and English, the two locales the settings screens
    /// render.
    pub fn ja_en(ja: impl Into<String>, en: impl Into<String>) -> Self {
        Self::ByLocale(BTreeMap::from([
            ("ja".to_owned(), ja.into()),
            ("en".to_owned(), en.into()),
        ]))
    }

    /// The text for `locale`: the exact locale, then its primary language
    /// subtag (`ja-JP` -> `ja`), then `"en"`, then `"ja"`, then the first
    /// entry, then `""`.
    pub fn resolve(&self, locale: &str) -> &str {
        match self {
            Self::Plain(text) => text,
            Self::ByLocale(map) => {
                if let Some(text) = map.get(locale) {
                    return text;
                }
                let primary = locale.split(['-', '_']).next().unwrap_or(locale);
                for key in [primary, "en", "ja"] {
                    if let Some(text) = map.get(key) {
                        return text;
                    }
                }
                map.values().next().map_or("", String::as_str)
            }
        }
    }
}

/// One motion a body can play.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MotionInfo {
    pub name: String,
    #[serde(rename = "loop", default)]
    pub loop_motion: bool,
    #[serde(default)]
    pub resting: bool,
}

/// The expressions a device's body can show, declared in `hello.presence.body`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct BodyCatalog {
    #[serde(default)]
    pub expressions: Vec<String>,
    #[serde(default)]
    pub motions: Vec<MotionInfo>,
    #[serde(default)]
    pub looks: Vec<String>,
    #[serde(default)]
    pub effects: Vec<String>,
}

impl BodyCatalog {
    /// Whether the device declared no body expressions at all.
    pub fn is_empty(&self) -> bool {
        self.expressions.is_empty()
            && self.motions.is_empty()
            && self.looks.is_empty()
            && self.effects.is_empty()
    }

    /// Whether the catalog names this expression.
    pub fn contains(&self, kind: ExpressionKind, name: &str) -> bool {
        match kind {
            ExpressionKind::Expr => self.expressions.iter().any(|n| n == name),
            ExpressionKind::Motion => self.motions.iter().any(|m| m.name == name),
            ExpressionKind::Look => self.looks.iter().any(|n| n == name),
            ExpressionKind::Effect => self.effects.iter().any(|n| n == name),
        }
    }
}

/// Where a tool is shown to the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    /// Only the work sessions see it, and `before_tool` guards it.
    #[default]
    Work,
    /// The dialogue head keeps it pinned and skips `before_tool`.
    HeadPinned,
}

/// One argument of a tool and what kind of thing it points at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ToolSubject {
    pub argument: String,
    pub kind: String,
}

/// A tool as a node or a plugin declares it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ToolDef {
    pub name: String,
    pub title: LocalizedText,
    pub description: String,
    #[serde(alias = "inputSchema")]
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub exposure: ToolExposure,
    #[serde(default = "default_risk")]
    pub risk: Risk,
    /// The MCP-standard hints; when given they say what the tool does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub external_io: bool,
    #[serde(default)]
    pub timeout_ms: Option<u32>,
    #[serde(default)]
    pub subjects: Vec<ToolSubject>,
    #[serde(default)]
    pub immediate: bool,
}

/// The risk a tool is held to when it declares none: mutating.
fn default_risk() -> Risk {
    Risk::Mutating
}

impl ToolDef {
    /// The risk that applies to the call: what the annotations imply when
    /// they are given, else the declared risk.
    pub fn effective_risk(&self) -> Risk {
        self.annotations
            .map_or(self.risk, ToolAnnotations::inferred_risk)
    }
}

/// Why a request was refused, as a stable machine-readable reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorReason {
    Unauthorized,
    Forbidden,
    NotFound,
    /// The companion is not on this device, or the device is not connected as
    /// a presence.
    NotPresent,
    CursorGone,
    InvalidInput,
    ChangedElsewhere,
    Conflict,
    UnsupportedVersion,
    RateLimited,
    Unavailable,
    Timeout,
    PartialEraseFailed,
    /// A typed standard resource route whose capability-providing plugin is
    /// turned off.
    PluginDisabled,
    Internal,
    /// The provider refused the key: it is wrong, expired or not allowed.
    ProviderAuth,
    /// The request does not fit the model's context window.
    ContextOverflow,
    /// The model, adapter or request names something the provider does not
    /// serve.
    UnsupportedInput,
}

/// One model a provider connection offers, as the settings screen lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ProviderModelInfo {
    pub id: String,
    pub label: String,
    pub modalities: Vec<Modality>,
    pub context_length: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub supports_images: bool,
    pub supports_tools: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_shaped_tool_defs_deserialize() -> anyhow::Result<()> {
        // MCP-shaped JSON: `inputSchema`, camelCase annotations, no `risk`.
        let def: ToolDef = serde_json::from_value(json!({
            "name": "workspace.read",
            "title": "ファイルを読み取る",
            "description": "Read a UTF-8 text file.",
            "inputSchema": { "type": "object" },
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
        }))?;
        assert_eq!(def.input_schema, json!({ "type": "object" }));
        assert_eq!(def.risk, Risk::Mutating, "no risk declared is mutating");
        assert_eq!(def.effective_risk(), Risk::ReadOnly);
        assert_eq!(
            def.annotations,
            Some(ToolAnnotations {
                read_only_hint: Some(true),
                destructive_hint: Some(false),
                open_world_hint: None,
            })
        );

        // The snake_case shape keeps working, and the declared risk applies.
        let def: ToolDef = serde_json::from_value(json!({
            "name": "workspace.write",
            "title": "書く",
            "description": "Write a file.",
            "input_schema": { "type": "object" },
            "risk": "external",
        }))?;
        assert_eq!(def.risk, Risk::External);
        assert_eq!(def.annotations, None);
        assert_eq!(def.effective_risk(), Risk::External);
        Ok(())
    }

    #[test]
    fn annotations_carry_mcp_names_and_only_the_given_hints() -> anyhow::Result<()> {
        let annotations = ToolAnnotations {
            open_world_hint: Some(true),
            ..ToolAnnotations::default()
        };
        assert_eq!(
            serde_json::to_value(annotations)?,
            json!({ "openWorldHint": true })
        );
        assert_eq!(serde_json::to_value(ToolAnnotations::default())?, json!({}));
        Ok(())
    }

    #[test]
    fn annotations_imply_a_risk() {
        let risk_of = |read_only, destructive, open_world| {
            ToolAnnotations {
                read_only_hint: read_only,
                destructive_hint: destructive,
                open_world_hint: open_world,
            }
            .inferred_risk()
        };
        assert_eq!(risk_of(Some(true), None, None), Risk::ReadOnly);
        assert_eq!(risk_of(Some(false), None, Some(true)), Risk::External);
        assert_eq!(risk_of(Some(false), Some(true), None), Risk::Mutating);
        assert_eq!(risk_of(None, None, None), Risk::Mutating);
        for risk in [Risk::ReadOnly, Risk::Mutating, Risk::External] {
            assert_eq!(risk.default_annotations().inferred_risk(), risk);
        }
    }

    #[test]
    fn localized_text_resolves_in_order() {
        let text = LocalizedText::ja_en("確認モード", "Approval mode");
        for (locale, expected) in [
            ("ja", "確認モード"),
            ("ja-JP", "確認モード"),
            ("en-US", "Approval mode"),
            ("fr", "Approval mode"),
        ] {
            assert_eq!(text.resolve(locale), expected, "{locale}");
        }
        assert_eq!(LocalizedText::Plain("hi".to_owned()).resolve("ja"), "hi");
        let sparse =
            LocalizedText::ByLocale(BTreeMap::from([("fr".to_owned(), "bonjour".to_owned())]));
        assert_eq!(sparse.resolve("de"), "bonjour");
        assert_eq!(LocalizedText::ByLocale(BTreeMap::new()).resolve("ja"), "");
    }

    #[test]
    fn a_body_catalog_answers_membership() {
        let catalog = BodyCatalog {
            expressions: vec!["happy".to_owned()],
            motions: vec![MotionInfo {
                name: "wave".to_owned(),
                loop_motion: false,
                resting: false,
            }],
            ..BodyCatalog::default()
        };
        assert!(!catalog.is_empty());
        assert!(catalog.contains(ExpressionKind::Expr, "happy"));
        assert!(catalog.contains(ExpressionKind::Motion, "wave"));
        assert!(!catalog.contains(ExpressionKind::Expr, "sad"));
        assert!(!catalog.contains(ExpressionKind::Look, "user"));
        assert!(BodyCatalog::default().is_empty());
    }

    #[test]
    fn an_untagged_text_schema_is_a_one_of() -> anyhow::Result<()> {
        use utoipa::PartialSchema;

        // `LocalizedText` is `#[serde(untagged)]`: a plain string or a locale
        // map, which OpenAPI can only express as a `oneOf`.
        let schema = serde_json::to_value(LocalizedText::schema())?;
        let text = schema.to_string();
        assert!(text.contains("oneOf"), "untagged schema: {text}");
        Ok(())
    }
}
