//! The generator behind `crates/ene-client-sdk/src/http/generated.rs`.
//!
//! [`render_http_client`] turns the checked-in OpenAPI 3.1 document into the
//! typed endpoint methods of `HostHttpClient`, so the client and the document
//! cannot disagree: a route, a path parameter or a body that moves there moves
//! here, and the code the host serves stays the only source of truth.
//!
//! The output is byte for byte what `cargo fmt` leaves, so the checked-in file,
//! the CLI and `tests/sync.rs` all compare plain strings and never run a
//! formatter.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;

/// The document the generated header names.
const SOURCE: &str = "schemas/openapi.json";

/// The HTTP methods, in the order one path's operations are emitted.
const METHODS: [&str; 5] = ["get", "post", "put", "delete", "patch"];

/// The `ene_domain::id` newtypes a path parameter may name; any other parameter
/// is a plain `&str`.
const DOMAIN_IDS: [&str; 10] = [
    "BlobId",
    "ClientId",
    "CompanionId",
    "ConnectionId",
    "MessageId",
    "PluginId",
    "TurnId",
    "UtteranceId",
    "WorkRunId",
    "WorkSessionId",
];

/// The path extension that names the `ene_protocol::http` query DTO of an
/// operation, which the document itself cannot express.
const QUERY_SCHEMA: &str = "x-ene-query-schema";

/// The DTOs `ene_protocol` defines in its `control` module and does not
/// re-export from `http`, so the generated code names the module they live in.
const CONTROL_SCHEMAS: [&str; 1] = ["ConnectionCheckView"];

/// The width `cargo fmt` wraps the generated lines at.
const MAX_WIDTH: usize = 100;

/// `cargo fmt`'s `chain_width`: a `self.call(..).await` that is the tail
/// expression of its block is broken before `.await` once it is wider than this.
const CHAIN_WIDTH: usize = 60;

/// Renders the whole `/v1/*` client of `ene-client-sdk` from `openapi_json`.
///
/// Every `paths` entry is emitted in sorted order, and both HTTP methods of one
/// path in [`METHODS`] order, so one document always renders one file.
pub fn render_http_client(openapi_json: &str) -> anyhow::Result<String> {
    let document: Value =
        serde_json::from_str(openapi_json).with_context(|| format!("{SOURCE} is not JSON"))?;
    let paths = document["paths"]
        .as_object()
        .with_context(|| format!("{SOURCE} holds no `paths` table"))?;

    let mut sorted: Vec<(&String, &Value)> = paths.iter().collect();
    sorted.sort_by_key(|(path, _)| *path);

    let mut endpoints = Vec::new();
    for (path, item) in sorted {
        for method in METHODS {
            if let Some(operation) = item.get(method) {
                endpoints.push(endpoint(path, method, operation)?);
            }
        }
    }
    ensure!(!endpoints.is_empty(), "{SOURCE} holds no operation");

    let mut out = String::new();
    header(&mut out)?;
    writeln!(out, "impl HostHttpClient {{")?;
    for (index, endpoint) in endpoints.iter().enumerate() {
        if index > 0 {
            writeln!(out)?;
        }
        render(&mut out, endpoint)?;
    }
    writeln!(out, "}}")?;
    Ok(out)
}

/// What an operation carries in its body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyKind {
    None,
    Json,
    Binary,
}

/// What an operation sends.
#[derive(Clone, Debug)]
enum Body {
    /// No body at all.
    None,
    /// A JSON body of this `ene_protocol::http` DTO.
    Json(String),
    /// Raw bytes, under the content type the caller picks or one fixed media type.
    Binary(BinaryType),
}

impl Body {
    fn kind(&self) -> BodyKind {
        match self {
            Self::None => BodyKind::None,
            Self::Json(_) => BodyKind::Json,
            Self::Binary(_) => BodyKind::Binary,
        }
    }
}

/// The content type a binary body goes out under.
#[derive(Clone, Debug)]
enum BinaryType {
    /// `application/octet-stream`: the caller names the type.
    Caller,
    /// Any other media type, such as `model/gltf-binary`, fixed by the document.
    Fixed(String),
}

/// What an operation answers with.
#[derive(Clone, Debug)]
enum Answer {
    /// A JSON body of this `ene_protocol::http` DTO.
    Json(String),
    /// Raw bytes.
    Binary,
    /// No body, as `202` and `204` send.
    Empty,
}

impl Answer {
    fn rendered(&self) -> String {
        match self {
            Self::Json(name) => format!("Result<{}, SdkError>", dto(name)),
            Self::Binary => "Result<Vec<u8>, SdkError>".to_owned(),
            Self::Empty => "Result<(), SdkError>".to_owned(),
        }
    }
}

/// One generated method, in the pieces the renderer writes.
#[derive(Debug)]
struct Endpoint {
    /// The route, for the messages that explain a refusal.
    route: String,
    name: String,
    summary: Vec<String>,
    /// The `Method::GET` half of the call.
    method: String,
    /// The path segments, as Rust expressions.
    segments: Vec<String>,
    /// The `&self`-following parameters, rendered.
    params: Vec<String>,
    /// The `HostHttpClient` helper the body calls.
    helper: &'static str,
    /// The arguments after the path segments.
    args: Vec<String>,
    /// The rendered `Result<..>` the method returns.
    answer: String,
}

/// One operation of the document, read into an [`Endpoint`].
fn endpoint(path: &str, method: &'static str, operation: &Value) -> anyhow::Result<Endpoint> {
    let route = format!("{} {path}", method.to_uppercase());
    let name = operation["operationId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .with_context(|| format!("{route} declares no `operationId`"))?;
    ensure!(
        is_identifier(name),
        "{route} is `{name}`, which is not a Rust identifier"
    );

    let parameters = operation["parameters"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut types = BTreeMap::new();
    for parameter in parameters {
        if parameter["in"] != "path" {
            continue;
        }
        let declared = parameter["name"]
            .as_str()
            .with_context(|| format!("{route} declares a path parameter without a name"))?;
        types.insert(declared.to_owned(), parameter_type(&parameter["schema"]));
    }

    let mut segments = Vec::new();
    let mut params = Vec::new();
    for segment in path.trim_start_matches('/').split('/') {
        match placeholder(segment) {
            Some(name) => {
                let kind = types.get(name).with_context(|| {
                    format!("{route} uses `{{{name}}}` but never declares it as a path parameter")
                })?;
                segments.push(segment_of(name, kind));
                params.push(format!("{name}: {kind}"));
            }
            None => {
                ensure!(
                    !segment.is_empty() && !segment.contains('"'),
                    "{route} has a segment `{segment}` the generator cannot emit"
                );
                segments.push(format!("\"{segment}\""));
            }
        }
    }

    let query = query_schema(&route, operation, parameters)?;
    if let Some(query) = &query {
        params.push(format!("query: &{}", dto(query)));
    }
    let body = request_body(&route, operation)?;
    let mut args = Vec::new();
    match &body {
        Body::None => {}
        Body::Json(name) => {
            params.push(format!("request: &{}", dto(name)));
            args.push("request".to_owned());
        }
        Body::Binary(BinaryType::Caller) => {
            params.push("bytes: Vec<u8>".to_owned());
            params.push("content_type: &str".to_owned());
            args.push("bytes".to_owned());
            args.push("content_type".to_owned());
        }
        Body::Binary(BinaryType::Fixed(media)) => {
            params.push("bytes: Vec<u8>".to_owned());
            args.push("bytes".to_owned());
            args.push(format!("\"{media}\""));
        }
    }

    let answer = success_response(&route, operation)?;
    if query.is_some() {
        match body.kind() {
            BodyKind::None => {}
            _ => bail!("{route} carries a body and a query; `http.rs` needs a helper for that"),
        }
        args.push("query".to_owned());
    }
    let helper = helper(&route, body.kind(), query.is_some(), &answer)?;

    Ok(Endpoint {
        route,
        name: name.to_owned(),
        summary: summary(operation),
        method: method.to_uppercase(),
        segments,
        params,
        helper,
        args,
        answer: answer.rendered(),
    })
}

/// Where the generated code reaches one `components.schemas` DTO.
fn dto(name: &str) -> String {
    match CONTROL_SCHEMAS.contains(&name) {
        true => format!("ene_protocol::control::{name}"),
        false => format!("ene_protocol::http::{name}"),
    }
}

/// The expression one path segment of a parameter binds.
///
/// A `&str` is already a segment; an id newtype is reached through `as_str`.
fn segment_of(name: &str, kind: &str) -> String {
    match kind.starts_with("&ene_domain::id::") {
        true => format!("{name}.as_str()"),
        false => name.to_owned(),
    }
}

/// The type a path parameter binds: its `ene_domain::id` newtype, or `&str`.
fn parameter_type(schema: &Value) -> String {
    match schema_name(schema) {
        Some(name) if DOMAIN_IDS.contains(&name) => format!("&ene_domain::id::{name}"),
        _ => "&str".to_owned(),
    }
}

/// The `Name` of a `#/components/schemas/<Name>` reference, if this is one.
fn schema_name(schema: &Value) -> Option<&str> {
    schema["$ref"]
        .as_str()?
        .strip_prefix("#/components/schemas/")
        .filter(|name| !name.is_empty())
}

/// The name inside a `{between braces}` path segment.
fn placeholder(segment: &str) -> Option<&str> {
    segment
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .filter(|inner| !inner.is_empty())
}

/// Whether `name` is a plain ASCII Rust identifier.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|each| each.is_ascii_alphanumeric() || each == '_')
}

/// The query DTO of an operation, from its [`QUERY_SCHEMA`] extension.
///
/// An operation that takes query parameters without that extension is refused:
/// otherwise its client method would silently drop them.
fn query_schema(
    route: &str,
    operation: &Value,
    parameters: &[Value],
) -> anyhow::Result<Option<String>> {
    let declared = parameters
        .iter()
        .any(|parameter| parameter["in"] == "query");
    match operation[QUERY_SCHEMA].as_str() {
        Some(name) => {
            ensure!(
                is_identifier(name),
                "{route} names its query DTO `{name}`, which is not a Rust identifier"
            );
            Ok(Some(name.to_owned()))
        }
        None => {
            ensure!(
                !declared,
                "{route} takes query parameters but its `#[utoipa::path]` declares no \
                 `extensions((\"{QUERY_SCHEMA}\" = json!(\"<DtoName>\")))`"
            );
            Ok(None)
        }
    }
}

/// The body of an operation: its JSON DTO, or the bytes it uploads.
fn request_body(route: &str, operation: &Value) -> anyhow::Result<Body> {
    let Some(body) = operation.get("requestBody") else {
        return Ok(Body::None);
    };
    let content = body["content"]
        .as_object()
        .with_context(|| format!("{route} declares a request body with no content"))?;
    if let Some(schema) = content.get("application/json").map(|json| &json["schema"]) {
        let name = schema_name(schema).with_context(|| {
            format!("{route} sends `application/json` that names no `components.schemas` DTO")
        })?;
        return Ok(Body::Json(name.to_owned()));
    }
    let mut media: Vec<(&String, &Value)> = content.iter().collect();
    media.sort_by_key(|(name, _)| *name);
    let (media_type, _) = media
        .into_iter()
        .find(|(_, entry)| is_binary(&entry["schema"]))
        .with_context(|| format!("{route} sends a body the generator cannot express"))?;
    Ok(Body::Binary(if media_type == "application/octet-stream" {
        BinaryType::Caller
    } else {
        BinaryType::Fixed(media_type.clone())
    }))
}

/// Whether a schema describes raw bytes.
fn is_binary(schema: &Value) -> bool {
    schema["type"] == "string" && schema["format"] == "binary"
}

/// The answer of a successful call, from its first `2xx` response.
fn success_response(route: &str, operation: &Value) -> anyhow::Result<Answer> {
    let responses = operation["responses"]
        .as_object()
        .with_context(|| format!("{route} declares no response"))?;
    let mut statuses: Vec<&String> = responses
        .keys()
        .filter(|status| status.starts_with('2'))
        .collect();
    statuses.sort();
    let status = statuses
        .first()
        .with_context(|| format!("{route} declares no `2xx` response"))?;
    let content = responses
        .get(*status)
        .map(|response| &response["content"])
        .and_then(Value::as_object);
    let Some(content) = content.filter(|content| !content.is_empty()) else {
        return Ok(Answer::Empty);
    };
    if let Some(schema) = content.get("application/json").map(|json| &json["schema"]) {
        let name = schema_name(schema).with_context(|| {
            format!("{route} answers `application/json` that names no `components.schemas` DTO")
        })?;
        return Ok(Answer::Json(name.to_owned()));
    }
    ensure!(
        content.values().any(|entry| is_binary(&entry["schema"])),
        "{route} answers a body the generator cannot express"
    );
    Ok(Answer::Binary)
}

/// The `HostHttpClient` helper that sends this body and decodes this answer.
fn helper(
    route: &str,
    body: BodyKind,
    query: bool,
    answer: &Answer,
) -> anyhow::Result<&'static str> {
    match (body, answer) {
        (BodyKind::None, Answer::Json(_)) => Ok(match query {
            false => "send_segments",
            true => "send_query_segments",
        }),
        (BodyKind::None, Answer::Empty) => Ok(match query {
            false => "send_empty_segments",
            true => "send_empty_query_segments",
        }),
        (BodyKind::None, Answer::Binary) => Ok("download_segments"),
        (BodyKind::Json, Answer::Json(_)) => Ok("send_json_segments"),
        (BodyKind::Json, Answer::Empty) => Ok("send_empty_json_segments"),
        (BodyKind::Binary, Answer::Json(_)) => Ok("send_binary_segments"),
        (BodyKind::Json, Answer::Binary) | (BodyKind::Binary, Answer::Empty | Answer::Binary) => {
            bail!(
                "{route} pairs this body with this answer, and `http.rs` has no helper for that: \
             add one beside the others"
            )
        }
    }
}

/// The summary of an operation as the `///` lines of its method.
fn summary(operation: &Value) -> Vec<String> {
    operation["summary"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

/// The file header: provenance, module documentation and the imports.
fn header(out: &mut String) -> anyhow::Result<()> {
    writeln!(
        out,
        "// @generated by ene-codegen from {SOURCE} — DO NOT EDIT."
    )?;
    writeln!(out, "// Regenerate with: just codegen")?;
    writeln!(out)?;
    writeln!(
        out,
        "//! The typed `/v1/*` endpoint methods of `HostHttpClient`, one per"
    )?;
    writeln!(
        out,
        "//! operation of `{SOURCE}`: their names, parameters, path"
    )?;
    writeln!(
        out,
        "//! segments and DTOs are the document's. `tools/ene-codegen` renders"
    )?;
    writeln!(
        out,
        "//! this file, and its `tests/sync.rs` fails until it is rendered again."
    )?;
    writeln!(out)?;
    writeln!(out, "use super::{{HostHttpClient, SdkError}};")?;
    writeln!(out, "use reqwest::Method;")?;
    writeln!(out)?;
    Ok(())
}

/// One method, in the exact shape `cargo fmt` keeps.
fn render(out: &mut String, endpoint: &Endpoint) -> anyhow::Result<()> {
    for line in &endpoint.summary {
        writeln!(out, "    /// {line}")?;
    }
    let params: Vec<String> = std::iter::once("&self".to_owned())
        .chain(endpoint.params.iter().cloned())
        .collect();
    let signature = format!(
        "    pub async fn {}({}) -> {} {{",
        endpoint.name,
        params.join(", "),
        endpoint.answer
    );
    if signature.chars().count() <= MAX_WIDTH {
        writeln!(out, "{signature}")?;
    } else {
        writeln!(out, "    pub async fn {}(", endpoint.name)?;
        for param in &params {
            writeln!(out, "        {param},")?;
        }
        writeln!(out, "    ) -> {} {{", endpoint.answer)?;
    }

    let segments = format!("[{}]", endpoint.segments.join(", "));
    ensure!(
        segments.chars().count() <= CHAIN_WIDTH
            && "        let segments = ".len() + segments.len() <= MAX_WIDTH,
        "the path segments of `{}` (`{segments}`) are wider than `cargo fmt` keeps on one line",
        endpoint.route
    );
    writeln!(out, "        let segments = {segments};")?;

    let mut call = format!(
        "self.{}(Method::{}, &segments",
        endpoint.helper, endpoint.method
    );
    for arg in &endpoint.args {
        call.push_str(", ");
        call.push_str(arg);
    }
    call.push(')');
    ensure!(
        "        ".len() + call.len() <= MAX_WIDTH,
        "the call of `{}` is wider than `cargo fmt` keeps on one line",
        endpoint.route
    );
    if call.len() + ".await".len() <= CHAIN_WIDTH {
        writeln!(out, "        {call}.await")?;
    } else {
        writeln!(out, "        {call}")?;
        writeln!(out, "            .await")?;
    }
    writeln!(out, "    }}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document with one operation, so a single rule can be checked.
    fn document(path: &str, method: &str, operation: Value) -> String {
        let mut item = serde_json::Map::new();
        item.insert(method.to_owned(), operation);
        let mut paths = serde_json::Map::new();
        paths.insert(path.to_owned(), Value::Object(item));
        let mut root = serde_json::Map::new();
        root.insert("paths".to_owned(), Value::Object(paths));
        Value::Object(root).to_string()
    }

    #[test]
    fn a_route_becomes_one_method_with_the_documents_types() -> anyhow::Result<()> {
        let json = document(
            "/v1/companions/{companion_id}/call",
            "post",
            serde_json::json!({
                "operationId": "call_companion",
                "summary": "`POST /v1/companions/{id}/call`: call one companion.",
                "parameters": [{
                    "name": "companion_id",
                    "in": "path",
                    "schema": { "$ref": "#/components/schemas/CompanionId" }
                }],
                "responses": { "204": { "description": "called" } }
            }),
        );
        let rendered = render_http_client(&json)?;
        assert!(
            rendered.contains(
                "    pub async fn call_companion(\n        &self,\n        \
                 companion_id: &ene_domain::id::CompanionId,\n    ) -> Result<(), SdkError> {"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "        let segments = [\"v1\", \"companions\", \
                 companion_id.as_str(), \"call\"];"
            ),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn a_query_dto_the_document_does_not_name_is_refused() {
        let json = document(
            "/v1/history",
            "get",
            serde_json::json!({
                "operationId": "history",
                "parameters": [{ "name": "limit", "in": "query", "schema": { "type": "integer" } }],
                "responses": { "200": { "description": "a page" } }
            }),
        );
        let error = render_http_client(&json).expect_err("a query without its extension");
        assert!(error.to_string().contains(QUERY_SCHEMA), "{error}");
    }

    #[test]
    fn the_query_extension_names_the_dto() -> anyhow::Result<()> {
        let json = document(
            "/v1/history",
            "get",
            serde_json::json!({
                "operationId": "history",
                "parameters": [{ "name": "limit", "in": "query", "schema": { "type": "integer" } }],
                "x-ene-query-schema": "HistoryQuery",
                "responses": {
                    "200": {
                        "description": "a page",
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/HistoryResponse" }
                            }
                        }
                    }
                }
            }),
        );
        let rendered = render_http_client(&json)?;
        assert!(
            rendered.contains("query: &ene_protocol::http::HistoryQuery,"),
            "{rendered}"
        );
        assert!(
            rendered.contains("self.send_query_segments(Method::GET, &segments, query)"),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn an_uploaded_binary_carries_the_documents_media_type() -> anyhow::Result<()> {
        let json = document(
            "/v1/avatars",
            "put",
            serde_json::json!({
                "operationId": "put_avatar",
                "requestBody": {
                    "content": {
                        "model/gltf-binary": { "schema": { "type": "string", "format": "binary" } }
                    }
                },
                "responses": {
                    "200": {
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/PutAvatarResponse" }
                            }
                        }
                    }
                }
            }),
        );
        let rendered = render_http_client(&json)?;
        assert!(rendered.contains("bytes: Vec<u8>,"), "{rendered}");
        assert!(
            rendered.contains("bytes, \"model/gltf-binary\")"),
            "{rendered}"
        );
        Ok(())
    }

    #[test]
    fn a_binary_answer_is_bytes() -> anyhow::Result<()> {
        let json = document(
            "/v1/avatars/{sha256}",
            "get",
            serde_json::json!({
                "operationId": "get_avatar",
                "parameters": [{ "name": "sha256", "in": "path", "schema": { "type": "string" } }],
                "responses": {
                    "200": {
                        "content": {
                            "model/gltf-binary": { "schema": { "type": "string", "format": "binary" } }
                        }
                    }
                }
            }),
        );
        let rendered = render_http_client(&json)?;
        assert!(
            rendered.contains("get_avatar(&self, sha256: &str)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("-> Result<Vec<u8>, SdkError> {"),
            "{rendered}"
        );
        assert!(
            rendered.contains("self.download_segments(Method::GET, &segments).await"),
            "{rendered}"
        );
        Ok(())
    }
}
