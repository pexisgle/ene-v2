//! The `ene-codegen` command line: render the SDK's HTTP client from an OpenAPI
//! document, or check that the checked-in file is still what it renders to.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::Parser;

/// Render the typed `/v1/*` client of `ene-client-sdk` from `schemas/openapi.json`.
#[derive(Debug, Parser)]
#[command(
    name = "ene-codegen",
    about = "Render the ene-client-sdk HTTP client from the host's OpenAPI document",
    version
)]
struct Args {
    /// The OpenAPI document to render from.
    #[arg(long, value_name = "PATH")]
    openapi: PathBuf,
    /// The Rust file to write, or to compare against with `--check`.
    #[arg(long, value_name = "PATH")]
    out: PathBuf,
    /// Compare instead of writing: exit non-zero when `--out` is stale.
    #[arg(long)]
    check: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let document = std::fs::read_to_string(&args.openapi)
        .with_context(|| format!("reading {}", args.openapi.display()))?;
    let rendered = ene_codegen::render_http_client(&document)?;
    if !args.check {
        return write(&args.out, &rendered);
    }
    let checked_in = std::fs::read_to_string(&args.out)
        .with_context(|| format!("reading {}", args.out.display()))?;
    if rendered != checked_in {
        bail!(
            "{} is stale ({}); regenerate it with `just codegen`",
            args.out.display(),
            first_difference(&rendered, &checked_in)
        );
    }
    Ok(())
}

/// Writes `text` to `path`, making its parent folders.
fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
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
