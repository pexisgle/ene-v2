//! The checked-in client is exactly what the generator renders, and every
//! operation of the document reaches it.
//!
//! A route that moves, a DTO that is renamed or a query extension that is
//! forgotten fails here until `just schemas` and `just codegen` have run, so the
//! SDK can never answer a document this host no longer serves.

use std::path::PathBuf;

use anyhow::Context as _;

/// The repository root, reached from this crate's folder.
fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// One file of the repository, with the error naming the path.
fn read(relative: &str) -> anyhow::Result<String> {
    let path = repo().join(relative);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

#[test]
fn the_generated_client_is_the_one_checked_in() -> anyhow::Result<()> {
    let rendered = ene_codegen::render_http_client(&read("schemas/openapi.json")?)?;
    let checked_in = read("crates/ene-client-sdk/src/http/generated.rs")?;
    anyhow::ensure!(
        rendered == checked_in,
        "crates/ene-client-sdk/src/http/generated.rs is stale ({}); \
         regenerate it with `just codegen`",
        first_difference(&rendered, &checked_in)
    );
    Ok(())
}

#[test]
fn every_operation_of_the_document_becomes_one_method() -> anyhow::Result<()> {
    let document = read("schemas/openapi.json")?;
    let parsed: serde_json::Value =
        serde_json::from_str(&document).context("schemas/openapi.json is not JSON")?;
    let paths = parsed["paths"]
        .as_object()
        .context("the document holds a `paths` table")?;
    let mut expected = 0;
    for (path, item) in paths {
        let item = item
            .as_object()
            .with_context(|| format!("{path} holds a path item"))?;
        for method in ["get", "post", "put", "delete", "patch"] {
            if item.contains_key(method) {
                expected += 1;
            }
        }
    }
    let generated = ene_codegen::render_http_client(&document)?
        .matches("    pub async fn ")
        .count();
    anyhow::ensure!(
        generated == expected,
        "the document has {expected} operations, the client {generated} methods"
    );
    Ok(())
}

/// Where two renderings first differ, so a stale file is easy to fix.
fn first_difference(rendered: &str, checked_in: &str) -> String {
    for (index, (made, kept)) in rendered.lines().zip(checked_in.lines()).enumerate() {
        if made != kept {
            return format!(
                "line {} differs: rendered `{made}`, checked in `{kept}`",
                index + 1
            );
        }
    }
    format!(
        "the rendering has {} lines, the checked-in file {}",
        rendered.lines().count(),
        checked_in.lines().count()
    )
}
