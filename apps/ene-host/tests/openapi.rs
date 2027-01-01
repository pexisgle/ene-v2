//! The two generated documents: that `schemas/` holds exactly what this build
//! publishes, that every operation names, tags and reaches only schemas that
//! exist, and that a running host serves the same document with no token.
//!
//! A change to a route, a frame or a schema fails these tests until
//! `schemas/openapi.json` and `schemas/asyncapi.json` are regenerated with
//! `cargo run -p ene-host -- openapi --output schemas/openapi.json` and
//! `cargo run -p ene-host -- asyncapi --output schemas/asyncapi.json`.

mod support;

use anyhow::{Context as _, ensure};
use ene_host::server::{http, openapi};
use serde_json::Value;
use std::collections::BTreeSet;
use support::{RawHttp, TestHost};

/// The HTTP methods a `PathItem` may hold an operation under.
const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "head", "patch", "options", "trace",
];

#[test]
fn the_openapi_document_is_the_one_checked_in() -> anyhow::Result<()> {
    let generated = openapi::openapi_json()?;
    let checked_in = checked_in("openapi.json")?;
    ensure!(
        generated == checked_in,
        "schemas/openapi.json is stale ({}). Regenerate it with \
         `cargo run -p ene-host -- openapi --output schemas/openapi.json`.",
        first_difference(&generated, &checked_in)
    );
    Ok(())
}

#[test]
fn the_asyncapi_document_is_the_one_checked_in() -> anyhow::Result<()> {
    let generated = openapi::asyncapi_json()?;
    let checked_in = checked_in("asyncapi.json")?;
    ensure!(
        generated == checked_in,
        "schemas/asyncapi.json is stale ({}). Regenerate it with \
         `cargo run -p ene-host -- asyncapi --output schemas/asyncapi.json`.",
        first_difference(&generated, &checked_in)
    );
    Ok(())
}

#[test]
fn every_operation_names_itself_tags_itself_and_reaches_only_known_schemas() -> anyhow::Result<()> {
    let document = serde_json::to_value(openapi::openapi())?;
    let schemas = schema_names(&document)?;
    let declared: BTreeSet<String> = names_of(&document["tags"])?;
    let operations = operations(&document)?;
    ensure!(!operations.is_empty(), "the document holds no operation");

    let mut named = BTreeSet::new();
    for (method, path, operation) in &operations {
        let what = format!("{method} {path}");
        let id = operation["operationId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .with_context(|| format!("{what} has no operation_id"))?;
        ensure!(named.insert(id.to_owned()), "two operations are `{id}`");
        let tags = operation["tags"]
            .as_array()
            .filter(|tags| !tags.is_empty())
            .with_context(|| format!("{what} carries no tag"))?;
        for tag in tags {
            let tag = tag
                .as_str()
                .with_context(|| format!("{what} names a tag that is no string"))?;
            ensure!(
                declared.contains(tag),
                "{what} is tagged `{tag}`, which the document never declares"
            );
        }
    }

    let mut references = Vec::new();
    refs_of(&document, &mut references);
    for reference in references {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .with_context(|| format!("`{reference}` points outside the schema table"))?;
        ensure!(
            schemas.contains(name),
            "`{reference}` names no schema in components.schemas"
        );
    }
    Ok(())
}

#[test]
fn both_transports_publish_one_set_of_control_frames() -> anyhow::Result<()> {
    let http_document = serde_json::to_value(openapi::openapi())?;
    let control_document = openapi::asyncapi()?;
    for frame in ["ClientControlFrame", "ServerControlFrame"] {
        ensure!(
            http_document["components"]["schemas"].get(frame).is_some(),
            "{frame} is missing from the OpenAPI schemas"
        );
        ensure!(
            control_document["components"]["schemas"]
                .get(frame)
                .is_some(),
            "{frame} is missing from the AsyncAPI schemas"
        );
    }
    ensure!(
        http_document["components"]["schemas"] == control_document["components"]["schemas"],
        "the two documents publish different schemas for the same frames"
    );
    // The Control WS has no HTTP operation of its own: it is described by the
    // AsyncAPI document, addressed by the same path the host listens on.
    let address = control_document["channels"]["control"]["address"]
        .as_str()
        .context("the control channel states its address")?;
    ensure!(
        address == http::CONTROL_WS_PATH,
        "the address is the socket's"
    );
    ensure!(
        http_document["paths"].get(address).is_none(),
        "the Control WS is not an HTTP path"
    );
    Ok(())
}

#[tokio::test]
async fn the_openapi_document_is_served_without_a_token() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let answer = RawHttp::anonymous(&host)
        .send("GET", "/v1/openapi.json")
        .await?;
    ensure!(
        answer.status() == reqwest::StatusCode::OK,
        "GET /v1/openapi.json answered {}",
        answer.status()
    );
    let content_type = answer
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    ensure!(
        content_type.starts_with("application/json"),
        "the document is served as {content_type}"
    );
    let served: Value = answer.json().await?;
    ensure!(
        served == serde_json::to_value(openapi::openapi())?,
        "the served document is not the one this build generates"
    );
    Ok(())
}

/// The generated file `schemas/<name>`, from this crate's folder.
fn checked_in(name: &str) -> anyhow::Result<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("schemas")
        .join(name);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

/// Where two documents first differ, so a stale file is easy to fix.
fn first_difference(generated: &str, checked_in: &str) -> String {
    for (index, (made, kept)) in generated.lines().zip(checked_in.lines()).enumerate() {
        if made != kept {
            return format!(
                "line {} differs\n  generated:  {made}\n  checked in: {kept}",
                index + 1
            );
        }
    }
    format!(
        "the generated document has {} lines, the checked-in one {}",
        generated.lines().count(),
        checked_in.lines().count()
    )
}

/// Every operation of the document as `(method, path, operation)`.
fn operations(document: &Value) -> anyhow::Result<Vec<(String, String, Value)>> {
    let paths = document["paths"]
        .as_object()
        .context("the document holds a path table")?;
    let mut operations = Vec::new();
    for (path, item) in paths {
        let item = item
            .as_object()
            .with_context(|| format!("{path} holds a path item"))?;
        for (key, operation) in item {
            if METHODS.contains(&key.as_str()) {
                operations.push((key.clone(), path.clone(), operation.clone()));
            }
        }
    }
    Ok(operations)
}

/// The names in `components.schemas`.
fn schema_names(document: &Value) -> anyhow::Result<BTreeSet<String>> {
    let schemas = document["components"]["schemas"]
        .as_object()
        .context("the document holds a schema table")?;
    Ok(schemas.keys().cloned().collect())
}

/// The `name` of every entry of a tag table.
fn names_of(tags: &Value) -> anyhow::Result<BTreeSet<String>> {
    let tags = tags.as_array().context("the document holds a tag table")?;
    tags.iter()
        .map(|tag| {
            tag["name"]
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("the tag {tag} has no name"))
        })
        .collect()
}

/// Every `$ref` string anywhere under `node`.
fn refs_of(node: &Value, found: &mut Vec<String>) {
    match node {
        Value::Object(object) => {
            for (key, value) in object {
                match (key.as_str(), value.as_str()) {
                    ("$ref", Some(reference)) => found.push(reference.to_owned()),
                    _ => refs_of(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| refs_of(item, found)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}
