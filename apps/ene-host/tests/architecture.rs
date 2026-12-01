//! Check the workspace boundaries on production code. Test-only item spans are
//! blanked with `syn` so diagnostics still point to the original line.
use anyhow::{Result, ensure};
use ignore::WalkBuilder;
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use syn::spanned::Spanned;

fn is_production(path: &Path) -> bool {
    let test_name = |name: &str| {
        matches!(name, "tests" | "examples") || name.ends_with("_test") || name.ends_with("_tests")
    };
    path.extension().is_some_and(|ext| ext == "rs")
        && path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name != "build" && !test_name(name))
        && !path
            .ancestors()
            .skip(1)
            .filter_map(Path::file_name)
            .any(|name| name.to_str().is_some_and(test_name))
}

/// A file with its production lines, and how many of them there are.
struct Production {
    /// The full text with `#[cfg(test)]` items blanked. Line numbers still
    /// point at the real file, which is what a violation report needs.
    text: String,
    /// How many lines survive the blanking. This is the count `max_prod_file_lines`
    /// ratchets; counting `text` instead would count the blanks too.
    lines: usize,
}

/// Blank every `#[cfg(test)]` item out of the file, keeping the rest.
///
/// Lines are blanked rather than removed so a reported line number still points
/// at the real file. Parsing with `syn` means a brace in a string literal or a
/// comment cannot move the boundary, which is what defeated the old brace count.
fn production_source(path: &Path) -> Result<Production> {
    let text = std::fs::read_to_string(path)?;
    let Ok(parsed) = syn::parse_file(&text) else {
        // Not parseable as an item list (a generated or macro-only file). Such
        // a file cannot carry a production item the rules look for.
        let lines = text.lines().count();
        return Ok(Production { text, lines });
    };
    let raw_lines: Vec<&str> = text.lines().collect();
    let mut keep = vec![true; raw_lines.len()];
    mask_per_test_items(&parsed.items, &mut keep);

    let mut out = String::with_capacity(text.len());
    let mut lines = 0;
    for (index, line) in raw_lines.iter().enumerate() {
        if keep.get(index).copied().unwrap_or(true) {
            out.push_str(line);
            lines += 1;
        }
        out.push('\n');
    }
    Ok(Production { text: out, lines })
}

/// Mark the line span of each `#[cfg(test)]` item as not-production, then walk
/// into inline modules, where test modules usually live.
fn mask_per_test_items(items: &[syn::Item], keep: &mut [bool]) {
    for item in items {
        if is_per_test(item_attrs(item)) {
            blank_item(item, keep);
            continue;
        }
        if let syn::Item::Mod(module) = item
            && let Some((_, statements)) = &module.content
        {
            mask_per_test_items(statements, keep);
        }
    }
}

/// The attributes `syn` records for each item kind these rules can see.
fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

/// Blank the item's whole line span, attributes included.
fn blank_item(item: &syn::Item, keep: &mut [bool]) {
    let attrs = item_attrs(item);
    let span = item.span();
    let first = attrs
        .first()
        .map_or_else(|| span.start().line, |attr| attr.span().start().line);
    let last = span.end().line;
    for slot in keep.iter_mut().take(last).skip(first.saturating_sub(1)) {
        *slot = false;
    }
}

fn is_per_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| requires_test(&meta))
    })
}

fn requires_test(meta: &syn::Meta) -> bool {
    let list = match meta {
        syn::Meta::Path(path) => return path.is_ident("test"),
        syn::Meta::List(list) => list,
        syn::Meta::NameValue(_) => return false,
    };
    let Ok(args) = list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    (list.path.is_ident("all") && args.iter().any(requires_test))
        || (list.path.is_ident("any") && !args.is_empty() && args.iter().all(requires_test))
}

/// Drop a trailing `//` comment while keeping `//` that sits inside a string.
fn strip_line_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '/' && line[index..].starts_with("//") {
            return &line[..index];
        }
    }
    line
}

const RULES: &[(&str, &str, &str)] = &[
    (
        "crates/ene-core",
        r"\bene_(?:rpc|host|desktop|client|avatar)\b",
        "core cannot depend on the wire protocol or an app",
    ),
    (
        "apps/ene-host/src/plugin_runtime",
        r"\b(?:crate|super)::model\b",
        "plugin services cannot depend on model adapters",
    ),
    (
        "apps/ene-host/src",
        r"&\s*(?:mut\s+)?World\b",
        "host state belongs to the actor",
    ),
    (
        "apps/ene-host/src/server",
        r"\b(?:World|Resource|NonSend|NonSendMut|SystemState|SystemParam|SystemSet|Bundle)\b|\b(?:Res|ResMut|Commands|Query|Entity)\s*<",
        "RPC cannot own ECS state",
    ),
    (
        "apps/ene-host/src/server",
        r"\bArc\s*<\s*(?:tokio::sync::|std::sync::)?(?:Mutex|RwLock)\b|\b(?:static\s+mut|OnceLock|lazy_static|LazyLock)\b",
        "RPC must use the actor handle for mutable state",
    ),
    (
        "",
        r"\b(?:block_on|block_in_place)\s*\(",
        "production code cannot block the executor",
    ),
];

#[test]
fn the_workspace_holds_its_architecture_ratchets() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let rules: Vec<_> = RULES
        .iter()
        .copied()
        .map(|(scope, pattern, reason)| {
            ensure!(
                root.join(scope).is_dir(),
                "missing architecture rule directory {scope}"
            );
            Ok((scope, Regex::new(pattern)?, reason))
        })
        .collect::<Result<_>>()?;
    let store = Path::new("apps/ene-host/src/store.rs");
    ensure!(root.join(store).is_file(), "missing {}", store.display());
    let module = Regex::new(r"\bcrate::([a-z_][a-z0-9_]*)")?;
    let impl_name = Regex::new(r"^\s*impl\b(?:<[^>{]*>)?\s+([A-Z][A-Za-z0-9_]*)\b([^\n{]*)")?;
    let trait_impl = Regex::new(r"\bfor\b")?;
    let mut impl_files: BTreeMap<(PathBuf, String), BTreeSet<PathBuf>> = BTreeMap::new();
    let mut failures = Vec::new();
    let walker = WalkBuilder::new(root.join("apps"))
        .add(root.join("crates"))
        .standard_filters(false)
        .build();
    for entry in walker {
        let entry = entry?;
        let path = entry.path().strip_prefix(&root)?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) || !is_production(path) {
            continue;
        }
        let source = production_source(entry.path())?;
        if source.lines > 500 {
            failures.push(format!(
                "{} has {} production lines (max 500)",
                path.display(),
                source.lines
            ));
        }
        let applicable: Vec<_> = rules
            .iter()
            .filter(|(scope, _, _)| path.starts_with(scope))
            .collect();
        let package: PathBuf = path.components().take(2).collect();
        for (index, line) in source.text.lines().enumerate() {
            let line = strip_line_comment(line);
            for (_, pattern, reason) in &applicable {
                if pattern.is_match(line) {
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
                    .captures_iter(line)
                    .any(|capture| &capture[1] != "error")
            {
                failures.push(format!(
                    "{}:{}: store can import only crate::error: {}",
                    path.display(),
                    index + 1,
                    line.trim()
                ));
            }
            if let Some(capture) = impl_name.captures(line)
                && !trait_impl.is_match(&capture[2])
            {
                impl_files
                    .entry((package.clone(), capture[1].to_owned()))
                    .or_default()
                    .insert(path.to_owned());
            }
        }
    }
    for ((package, name), files) in impl_files {
        let max = if package == Path::new("apps/ene-host") && name == "Actor" {
            4
        } else {
            3
        };
        if files.len() > max {
            failures.push(format!(
                "{}::{name} has impls in {} files (max {max}): {files:?}",
                package.display(),
                files.len()
            ));
        }
    }
    failures.sort();
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn stripper_ignores_test_items_and_keeps_production_lines() -> Result<()> {
    let sample = concat!(
        "fn before() {}\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    // { stray brace in a comment\n",
        "    fn it() { let _ = \"}\"; }\n",
        "}\n",
        "fn after() {}\n",
        "#[cfg(any(test, feature = \"x\"))]\n",
        "fn production_feature() {}\n",
    );
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("sample.rs");
    std::fs::write(&path, sample)?;
    let stripped = production_source(&path)?.text;
    let kept: Vec<&str> = stripped
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        kept,
        vec![
            "fn before() {}",
            "fn after() {}",
            "#[cfg(any(test, feature = \"x\"))]",
            "fn production_feature() {}"
        ],
        "only non-test production lines may survive the strip"
    );
    Ok(())
}

#[test]
fn stripper_preserves_line_numbers() -> Result<()> {
    let sample = "#[cfg(test)]\nmod tests {\n    fn it() {}\n}\nfn after() {}\n";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("sample.rs");
    std::fs::write(&path, sample)?;
    let stripped = production_source(&path)?.text;
    assert_eq!(
        stripped.lines().count(),
        sample.lines().count(),
        "blanking must not shift the line numbers the rules report"
    );
    let after_line = stripped
        .lines()
        .position(|line| line == "fn after() {}")
        .map(|index| index + 1);
    assert_eq!(after_line, Some(5), "`fn after` must stay on line 5");
    Ok(())
}
