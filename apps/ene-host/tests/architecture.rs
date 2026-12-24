//! Boundary rules that clippy cannot express. Test modules sit at the end of a
//! file, so everything from the first `#[cfg(test)]` on is not checked.

use anyhow::{Result, ensure};
use ignore::WalkBuilder;
use regex::Regex;
use std::path::Path;

const RULES: &[(&str, &str, &str)] = &[
    (
        "crates/ene-core",
        r"\bene_(?:rpc|host|client)\b",
        "core cannot depend on the wire protocol or an app",
    ),
    (
        "apps/ene-host/src/server",
        r"\bArc\s*<\s*(?:tokio::sync::|std::sync::)?(?:Mutex|RwLock)\b|\b(?:static\s+mut|OnceLock|LazyLock)\b",
        "RPC must use the actor handle for mutable state",
    ),
];

fn production(text: &str) -> &str {
    text.find("#[cfg(test)]").map_or(text, |end| &text[..end])
}

#[test]
fn the_workspace_holds_its_boundaries() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let rules = RULES
        .iter()
        .map(|&(scope, pattern, reason)| {
            ensure!(
                root.join(scope).is_dir(),
                "missing architecture rule directory {scope}"
            );
            Ok((scope, Regex::new(pattern)?, reason))
        })
        .collect::<Result<Vec<_>>>()?;
    let store = Path::new("apps/ene-host/src/store.rs");
    ensure!(root.join(store).is_file(), "missing {}", store.display());
    let module = Regex::new(r"\bcrate::([a-z_][a-z0-9_]*)")?;
    // A record is only named by the module that keeps all of them.
    let records = Regex::new(r"(?i)\b(?:FROM|INTO|UPDATE)\s+records\b")?;
    let mut failures = Vec::new();
    let walker = WalkBuilder::new(root.join("apps"))
        .add(root.join("crates"))
        .standard_filters(false)
        .build();
    for entry in walker {
        let entry = entry?;
        let path = entry.path().strip_prefix(&root)?;
        let tests = path
            .components()
            .any(|part| matches!(part.as_os_str().to_str(), Some("tests" | "target")));
        if tests
            || !entry.file_type().is_some_and(|kind| kind.is_file())
            || path.extension().is_none_or(|ext| ext != "rs")
            || path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("_tests"))
        {
            continue;
        }
        let text = std::fs::read_to_string(entry.path())?;
        for (index, line) in production(&text).lines().enumerate() {
            let code = line.split_once("//").map_or(line, |(code, _)| code);
            // A module is its own file and the folder of the same name.
            let named = path.with_extension("");
            for (_, pattern, reason) in rules.iter().filter(|(scope, ..)| named.starts_with(scope))
            {
                if pattern.is_match(code) {
                    failures.push(format!(
                        "{}:{}: {reason}: {}",
                        path.display(),
                        index + 1,
                        line.trim()
                    ));
                }
            }
            if path == store
                && module
                    .captures_iter(code)
                    .any(|capture| &capture[1] != "error")
            {
                failures.push(format!(
                    "{}:{}: store can import only crate::error: {}",
                    path.display(),
                    index + 1,
                    line.trim()
                ));
            }
            if path != store && records.is_match(code) {
                failures.push(format!(
                    "{}:{}: only store may name the records table: {}",
                    path.display(),
                    index + 1,
                    line.trim()
                ));
            }
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
