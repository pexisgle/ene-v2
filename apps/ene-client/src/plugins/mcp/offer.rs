//! What a plugin offers of a tool an MCP server declares.

use crate::plugins::manifest::Offer;
use anyhow::{Result, bail, ensure};
use rmcp::model::Tool;
use serde_json::{Map, Value};
use std::{borrow::Cow, sync::Arc};

/// Keywords that describe the arguments together rather than one by one. A
/// schema that uses one names arguments as a group, so cutting its properties
/// down would leave the removed ones named somewhere; such a tool is not
/// offered at all.
const WHOLE_SCHEMA: &[&str] = &[
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "$ref",
    "dependentRequired",
    "dependentSchemas",
    "dependencies",
    "patternProperties",
    "propertyNames",
];

/// The tool as this plugin offers it: the server's own schema for the arguments
/// the plugin names, with the plugin's description of the tool and of each
/// argument, so types, enums and bounds stay the server's.
///
/// The schema is cut down, never rewritten, and `additionalProperties` becomes
/// false, so a model sees exactly what it may send. A tool the plugin and the server disagree about is
/// refused rather than offered, since it could only fail: one the plugin names
/// an argument of that the server does not declare, one the server requires an
/// argument the plugin does not offer, or one whose schema speaks about its
/// arguments as a whole.
pub(super) fn derive(mut spec: Tool, offer: &Offer) -> Result<Tool> {
    let name = spec.name.clone().into_owned();
    if let Some(description) = &offer.description {
        spec.description = Some(Cow::Owned(description.clone()));
    }
    let schema = Arc::make_mut(&mut spec.input_schema);
    schema.insert("additionalProperties".into(), Value::Bool(false));
    let Some(arguments) = &offer.arguments else {
        // Nothing is cut away, so nothing can be left dangling.
        return Ok(spec);
    };
    for keyword in WHOLE_SCHEMA {
        ensure!(
            !schema.contains_key(*keyword),
            "{name} describes its arguments together with {keyword}, so they cannot \
             be offered one by one"
        );
    }
    let declared = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut offered = Map::new();
    for (argument, description) in arguments {
        let Some(argument_schema) = declared.get(argument) else {
            bail!("{name} takes no argument {argument}");
        };
        let mut argument_schema = argument_schema.clone();
        if let Some(description) = description {
            let Some(object) = argument_schema.as_object_mut() else {
                bail!("{name} describes the argument {argument} with no room for a description");
            };
            object.insert("description".into(), Value::String(description.clone()));
        }
        offered.insert(argument.clone(), argument_schema);
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for argument in required.iter().filter_map(Value::as_str) {
            ensure!(
                arguments.contains_key(argument),
                "{name} requires the argument {argument}, which this plugin does not offer"
            );
        }
    }
    schema.insert("properties".into(), Value::Object(offered));
    Ok(spec)
}

/// Refuses an argument the plugin does not offer, naming it and what is on
/// offer instead, so a model can correct itself.
pub(super) fn refuse_unoffered(spec: &Tool, arguments: &Value) -> Result<()> {
    let offered = spec.input_schema.get("properties");
    let (Some(offered), Some(arguments)) =
        (offered.and_then(Value::as_object), arguments.as_object())
    else {
        // The server's own checks speak for a schema or a call without names.
        return Ok(());
    };
    for argument in arguments.keys() {
        if !offered.contains_key(argument) {
            let names: Vec<&str> = offered.keys().map(String::as_str).collect();
            bail!(
                "{} does not take the argument {argument}; this plugin offers {}",
                spec.name,
                names.join(", ")
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A tool as the server writes it in its listing.
    fn declared(spec: Value) -> Tool {
        serde_json::from_value(spec).expect("a tool a server can list")
    }

    /// What a plugin offers, with `arguments` as `plugin.json` writes them.
    fn offering(arguments: Value) -> Offer {
        Offer {
            description: None,
            arguments: Some(serde_json::from_value(arguments).expect("an argument map")),
        }
    }

    /// A window's `click` as cua-driver declares it: a long description, and
    /// arguments that make no sense here.
    fn click() -> Tool {
        declared(json!({
            "name": "click",
            "description": "Left-click against a target pid. Prefer `element_token` over pixels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pid": {"type": "integer", "description": "Target process ID."},
                    "x": {"type": "number", "description": "X in window-local screenshot pixels."},
                    "session": {"type": "string", "description": "A short public session label."},
                    "button": {"type": "string", "enum": ["left", "right"], "description": "Mouse button."},
                },
                "required": ["pid"],
            },
        }))
    }

    fn schema_of(spec: &Tool) -> Value {
        Value::Object((*spec.input_schema).clone())
    }

    /// Only the arguments the plugin names are offered, in the plugin's words
    /// where it writes some and in the server's where it writes `null`; the
    /// types, enums and bounds stay the server's, and `required` keeps only what
    /// is still offered.
    #[test]
    fn a_tool_is_offered_with_only_the_arguments_the_plugin_names() -> Result<()> {
        let offer = Offer {
            description: Some("Click one element of a window.".into()),
            ..offering(json!({"pid": "The window's process.", "button": null}))
        };
        let spec = derive(click(), &offer)?;
        assert_eq!(
            spec.description.as_deref(),
            Some("Click one element of a window.")
        );
        assert_eq!(
            schema_of(&spec),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "pid": {"type": "integer", "description": "The window's process."},
                    "button": {"type": "string", "enum": ["left", "right"],
                               "description": "Mouse button."},
                },
                "required": ["pid"],
            })
        );
        Ok(())
    }

    /// An entry of `{}` offers the tool as the server declares it, with nothing
    /// added on top.
    #[test]
    fn an_empty_entry_offers_the_tool_as_the_server_declares_it() -> Result<()> {
        let declared = click();
        let spec = derive(declared.clone(), &Offer::default())?;
        assert_eq!(spec.description, declared.description);
        let schema = schema_of(&spec);
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["properties"], schema_of(&declared)["properties"]);
        assert_eq!(schema["required"], schema_of(&declared)["required"]);
        Ok(())
    }

    /// An empty argument map offers no argument at all, which is how a tool that
    /// needs nothing is narrowed to what it really needs.
    #[test]
    fn an_empty_argument_map_offers_no_argument() -> Result<()> {
        let listing = declared(json!({
            "name": "list_apps",
            "inputSchema": {
                "type": "object",
                "properties": {"session": {"type": "string"}},
            },
        }));
        let spec = derive(listing, &offering(json!({})))?;
        assert_eq!(
            schema_of(&spec),
            json!({"type": "object", "additionalProperties": false, "properties": {}})
        );
        Ok(())
    }

    /// A tool the plugin and the server disagree about is refused instead of
    /// offered, and the reason names what is wrong: a tool that can only fail
    /// would cost a call and an approval.
    #[test]
    fn a_tool_the_plugin_and_the_server_disagree_about_is_not_offered() -> Result<()> {
        // An argument the server does not declare.
        let error = derive(click(), &offering(json!({"element_token": null})))
            .expect_err("the server declares no element_token");
        assert!(error.to_string().contains("element_token"), "{error}");
        // An argument the server requires, which the plugin does not offer.
        let error =
            derive(click(), &offering(json!({"session": null}))).expect_err("pid is required");
        assert!(error.to_string().contains("pid"), "{error}");
        // A schema that speaks about its arguments as a group cannot lose one.
        let grouped = declared(json!({
            "name": "scroll",
            "inputSchema": {
                "type": "object",
                "anyOf": [{"required": ["direction"]}],
                "properties": {"direction": {"type": "string"}, "session": {"type": "string"}},
            },
        }));
        let error = derive(grouped, &offering(json!({"direction": null}))).expect_err("anyOf");
        assert!(error.to_string().contains("anyOf"), "{error}");
        Ok(())
    }

    /// An argument the plugin does not offer is refused by name, with what is on
    /// offer instead, before the server can be asked to run anything.
    #[test]
    fn an_argument_the_plugin_does_not_offer_is_refused() -> Result<()> {
        let spec = derive(click(), &offering(json!({"pid": null, "button": null})))?;
        refuse_unoffered(&spec, &json!({"pid": 2222, "button": "left"}))?;
        // One the schema leaves out, which a model can still invent.
        let invented = json!({"pid": 2222, "delivery_mode": "foreground"});
        let error = refuse_unoffered(&spec, &invented).expect_err("not offered");
        assert!(error.to_string().contains("delivery_mode"), "{error}");
        assert!(error.to_string().contains("button, pid"), "{error}");
        // Naming nothing changes nothing: the server's own checks speak then.
        refuse_unoffered(&spec, &json!({}))
    }
}
