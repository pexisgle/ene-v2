//! The one table of workspace tools, offered identically to model and host.

use crate::{
    Browse, EditArgs, FindArgs, GrepArgs, OUTPUT_LIMIT, ReadArgs, Search, Workspace, WriteArgs,
    decode_bounded_image, glob, process,
};
use anyhow::{Context as _, Result, bail, ensure};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder, imageops::FilterType};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::{sync::Arc, time::Duration};

/// A hung command must not hold the caller, so every call is bounded.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest edge of a picture the workspace returns.
const EDGE: u32 = 1280;
/// Largest JPEG the workspace returns.
const JPEG_LIMIT: usize = 512 * 1024;

/// What a call acts on; a rule pattern only ever sees the argument named here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Subject {
    Path,
    Command,
}

impl Subject {
    pub fn argument(self) -> &'static str {
        if self == Self::Path {
            "path"
        } else {
            "command"
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Run {
    /// Blocks on file work, so [`run`] moves it off the async thread.
    Files(fn(&Workspace, Value) -> Result<Output>),
    Shell,
}

#[derive(Debug)]
pub struct Tool {
    pub name: &'static str,
    /// Japanese, shown on the approval card.
    pub title: &'static str,
    pub description: &'static str,
    pub read_only: bool,
    pub subject: Subject,
    pub schema: fn() -> Value,
    check: fn(Value) -> Result<()>,
    run: Run,
}

impl Tool {
    /// Checks a call's arguments, so an invalid call is refused before approval.
    pub fn validate(&self, arguments: &Map<String, Value>) -> Result<()> {
        (self.check)(Value::Object(arguments.clone()))
    }

    /// The text a call names for the declared argument. A command is required,
    /// since a command is approved per command.
    pub fn subject_of(&self, arguments: &Map<String, Value>) -> Result<Option<String>> {
        match (self.subject, arguments.get(self.subject.argument())) {
            (_, Some(Value::String(text))) => Ok(Some(text.clone())),
            (Subject::Command, _) => bail!("a command is required"),
            (Subject::Path, Some(_)) => bail!("a path must be text"),
            (Subject::Path, None) => Ok(None),
        }
    }
}

/// What a call returned: JSON metadata, and the one picture a read may carry.
#[derive(Debug)]
pub struct Output {
    pub metadata: Value,
    pub image: Option<Image>,
}

/// A JPEG picture, sized as the desktop shows it or the host hands it on.
#[derive(Debug)]
pub struct Image {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Output {
    fn json<T: Serialize>(metadata: T) -> Result<Self> {
        Ok(serde_json::to_value(metadata)?.into())
    }
}

impl From<Value> for Output {
    fn from(metadata: Value) -> Self {
        Self {
            metadata,
            image: None,
        }
    }
}

// Declares each tool's schema, parser and runner together; `(read_only)` marks
// a tool the host runs without approval.
macro_rules! file_tool {
    (@read_only) => { false };
    (@read_only read_only) => { true };
    ($name:literal $(($read_only:ident))?: $title:literal, $description:literal, $args:ty, $run:expr) => {
        Tool {
            name: $name,
            title: $title,
            description: $description,
            read_only: file_tool!(@read_only $($read_only)?),
            subject: Subject::Path,
            schema: || schema::<$args>(),
            check: |arguments| parse::<$args>(arguments).map(|_| ()),
            run: Run::Files($run),
        }
    };
}

/// Every workspace tool, in the order both sides offer them.
pub fn tools() -> &'static [Tool] {
    static TOOLS: &[Tool] = &[
        file_tool! { "read" (read_only): "ファイルを読む", "Read text by line or a PNG, JPEG, GIF or WebP image.", ReadArgs, |workspace, arguments| read(workspace, &parse(arguments)?) },
        file_tool! { "write": "ファイルを作成・上書きする", "Create a UTF-8 file in an existing folder, or replace one whose revision was read.", WriteArgs, |workspace, arguments| Output::json(workspace.write(&parse(arguments)?)?) },
        file_tool! { "edit": "ファイルの一部を書き換える", "Apply exact replacements in order. Each oldText must match exactly once. Save only if all replacements succeed.", EditArgs, |workspace, arguments| Output::json(workspace.edit(&parse(arguments)?)?) },
        file_tool! { "grep" (read_only): "ファイル内の文字を検索する", "Search UTF-8 files for matching lines. Pattern is a Rust regular expression. Path defaults to the workspace.", GrepArgs, |workspace, arguments| grep(workspace, &parse(arguments)?) },
        file_tool! { "find" (read_only): "ファイルを名前で探す", "Find paths matching a glob, for example **/*.rs. Path defaults to the workspace.", FindArgs, |workspace, arguments| find(workspace, &parse(arguments)?) },
        file_tool! { "ls" (read_only): "フォルダーの中身を一覧する", "List a directory. Path defaults to the workspace.", Browse, |workspace, arguments| Output::json(workspace.search(&parse(arguments)?, Search::List)?) },
        SHELL_TOOL,
    ];
    TOOLS
}

pub fn tool(name: &str) -> Option<&'static Tool> {
    tools().iter().find(|tool| tool.name == name)
}

/// Runs one tool; file work blocks, so it moves to the blocking pool.
pub async fn run(workspace: &Arc<Workspace>, tool: &Tool, arguments: Value) -> Result<Output> {
    match tool.run {
        Run::Shell => shell(workspace, &command(arguments)?, COMMAND_TIMEOUT).await,
        Run::Files(run) => {
            let workspace = workspace.clone();
            tokio::task::spawn_blocking(move || run(&workspace, arguments)).await?
        }
    }
}

/// Encodes pixels as a JPEG within the frame and size limits.
pub fn encode_image(mut pixels: image::RgbImage) -> Result<Image> {
    let size = pixels.dimensions();
    let edge = size.0.max(size.1);
    if edge > EDGE {
        let scale = |v| (u64::from(v) * u64::from(EDGE) / u64::from(edge)).max(1) as u32;
        let (width, height) = (scale(size.0), scale(size.1));
        pixels = image::imageops::resize(&pixels, width, height, FilterType::Triangle);
    }
    let (width, height) = pixels.dimensions();
    let mut jpeg = Vec::new();
    for quality in [75, 55, 35] {
        jpeg.clear();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
        encoder.encode(pixels.as_raw(), width, height, ExtendedColorType::Rgb8)?;
        if jpeg.len() <= JPEG_LIMIT {
            break;
        }
    }
    if jpeg.len() > JPEG_LIMIT {
        bail!("picture exceeds the supported size");
    }
    Ok(Image {
        jpeg,
        width,
        height,
    })
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T> {
    serde_json::from_value(arguments).context("invalid workspace tool arguments")
}

/// The JSON schema of a tool's arguments, inline and without a meta schema.
fn schema<T: JsonSchema>() -> Value {
    let mut settings = schemars::generate::SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    settings.meta_schema = None;
    let generator = settings.into_generator();
    generator.into_root_schema_for::<T>().to_value()
}

fn read(workspace: &Workspace, args: &ReadArgs) -> Result<Output> {
    // Only the bytes say whether the file is text or an image.
    let bytes = workspace.load(&args.path)?;
    if image::guess_format(&bytes).is_ok_and(|format| format.can_read()) {
        let pixels = decode_bounded_image(&bytes)?.into_rgb8();
        let mut output = Output::from(json!({"path": args.path}));
        output.image = Some(encode_image(pixels)?);
        return Ok(output);
    }
    Output::json(workspace.read(args)?)
}

fn grep(workspace: &Workspace, arguments: &GrepArgs) -> Result<Output> {
    let escaped = arguments.literal.then(|| regex::escape(&arguments.pattern));
    let pattern = escaped.as_deref().unwrap_or(&arguments.pattern);
    let regex = regex::RegexBuilder::new(pattern)
        .case_insensitive(arguments.ignore_case)
        .build()?;
    let filter = arguments.glob.as_deref().map(glob).transpose()?;
    let search = Search::Grep {
        regex: &regex,
        glob: filter.as_ref(),
    };
    Output::json(workspace.search(&arguments.browse, search)?)
}

fn find(workspace: &Workspace, arguments: &FindArgs) -> Result<Output> {
    let pattern = glob(&arguments.pattern)?;
    Output::json(workspace.search(&arguments.browse, Search::Find(&pattern))?)
}

#[derive(Deserialize, JsonSchema)]
struct ShellArgs {
    /// The command line to run inside the workspace.
    command: String,
}

/// The platform shell: name, program and card text.
#[cfg(windows)]
const SHELL: (&str, &str, &str) = ("powershell", "powershell.exe", SHELL_CARD);
#[cfg(windows)]
const SHELL_CARD: &str = "Run a PowerShell command inside the workspace. Every command is \
     visible to the host and passes the approval boundary.";
#[cfg(not(windows))]
const SHELL: (&str, &str, &str) = ("bash", "bash", SHELL_CARD);
#[cfg(not(windows))]
const SHELL_CARD: &str = "Run a bash command inside the workspace. Every command is visible \
     to the host and passes the approval boundary.";

/// Approved per command, so `command` is the subject a rule pattern sees.
const SHELL_TOOL: Tool = Tool {
    name: SHELL.0,
    title: "作業フォルダーでコマンドを実行する",
    description: SHELL.2,
    read_only: false,
    subject: Subject::Command,
    schema: || schema::<ShellArgs>(),
    check: |arguments| command(arguments).map(|_| ()),
    run: Run::Shell,
};

fn command(arguments: Value) -> Result<String> {
    let ShellArgs { command } = parse(arguments)?;
    ensure!(!command.trim().is_empty(), "a command is required");
    Ok(command)
}

async fn shell(workspace: &Workspace, command: &str, timeout: Duration) -> Result<Output> {
    let mut prepared = process::prepare(SHELL.1, Some(workspace.path()));
    arguments(&mut prepared, command);
    // `output_bounded` owns a `KillOnDrop` child, so a dropped run reaps it.
    let output = tokio::time::timeout(timeout, process::output_bounded(prepared, OUTPUT_LIMIT))
        .await
        .map_err(|_| anyhow::anyhow!("the command exceeded the 60 second limit"))??;
    Ok(json!({
        "success": output.status.success(),
        "exit_code": output.status.code(),
        "stdout": output.stdout_text(),
        "stderr": output.stderr_text(),
        "truncated": output.truncated,
    })
    .into())
}

/// The platform shell's own way of taking a command line.
fn arguments(child: &mut tokio::process::Command, command: &str) {
    if cfg!(windows) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        // `-EncodedCommand` takes UTF-16LE, which keeps quoting out of the way.
        let script = format!("[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); {command}");
        let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        child
            .args(["-NoLogo", "-NoProfile"])
            .args(["-NonInteractive", "-EncodedCommand"])
            .arg(STANDARD.encode(encoded));
    } else {
        child.args(["--noprofile", "--norc", "-c", command]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> Result<(tempfile::TempDir, Arc<Workspace>)> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        Ok((directory, Arc::new(workspace)))
    }

    async fn run_named(workspace: &Arc<Workspace>, name: &str, args: Value) -> Result<Output> {
        run(workspace, tool(name).expect("a declared tool"), args).await
    }

    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn tools_declare_and_validate_their_arguments() {
        let expected = [
            ("read", "ファイルを読む", true, Subject::Path),
            ("write", "ファイルを作成・上書きする", false, Subject::Path),
            ("edit", "ファイルの一部を書き換える", false, Subject::Path),
            ("grep", "ファイル内の文字を検索する", true, Subject::Path),
            ("find", "ファイルを名前で探す", true, Subject::Path),
            ("ls", "フォルダーの中身を一覧する", true, Subject::Path),
            (
                SHELL.0,
                "作業フォルダーでコマンドを実行する",
                false,
                Subject::Command,
            ),
        ];
        assert_eq!(tools().len(), expected.len());
        for (tool, (name, title, read_only, subject)) in tools().iter().zip(expected) {
            assert_eq!(tool.name, name);
            assert_eq!(tool.title, title);
            assert_eq!(tool.read_only, read_only);
            assert_eq!(tool.subject, subject);
            let schema = (tool.schema)();
            assert!(schema["properties"].get(subject.argument()).is_some());
        }
        let shell = tool(SHELL.0).expect("the platform shell");
        for (arguments, validate_err, subject_err) in [
            (json!({}), true, true),
            (json!({"command": 7}), true, true),
            (json!({"command": ""}), true, false),
            (json!({"command": "  "}), true, false),
        ] {
            let arguments = object(&arguments);
            assert_eq!(shell.validate(&arguments).is_err(), validate_err);
            assert_eq!(shell.subject_of(&arguments).is_err(), subject_err);
        }
        let named = object(&json!({"command": "cargo test"}));
        assert!(shell.validate(&named).is_ok());
        let subject = shell.subject_of(&named).ok().flatten();
        assert_eq!(subject.as_deref(), Some("cargo test"));
        let read = tool("read").expect("read");
        assert_eq!(read.subject_of(&Map::new()).ok().flatten(), None);
        assert!(read.validate(&Map::new()).is_err());
        let path = object(&json!({"path": "notes.md"}));
        let subject = read.subject_of(&path).ok().flatten();
        assert_eq!(subject.as_deref(), Some("notes.md"));
    }

    #[tokio::test]
    async fn a_read_of_an_image_returns_a_picture() -> Result<()> {
        let (directory, workspace) = workspace()?;
        image::RgbImage::new(2, 3).save(directory.path().join("tiny.png"))?;
        let args = json!({"path": "tiny.png"});
        let output = run_named(&workspace, "read", args).await?;
        assert_eq!(output.metadata, json!({"path": "tiny.png"}));
        let picture = output.image.expect("an image read must carry a picture");
        assert_eq!((picture.width, picture.height), (2, 3));
        assert!(picture.jpeg.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[tokio::test]
    async fn a_write_requires_the_revision_that_was_read() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let path = directory.path().join("notes.md");
        let args = json!({"path": "notes.md", "content": "before", "revision": null});
        run_named(&workspace, "write", args).await?;
        let args = json!({"path": "notes.md"});
        let read = run_named(&workspace, "read", args).await?;
        let revision = read.metadata["revision"].as_str().expect("a revision");
        let revision = revision.to_owned();
        std::fs::write(&path, "changed by user")?;
        let args = json!({"path": "notes.md", "content": "overwrite", "revision": revision});
        let stale = run_named(&workspace, "write", args).await;
        let error = stale.unwrap_err().to_string();
        assert_eq!(error, "file contents changed since the last read");
        let args = json!({"path": "notes.md", "content": "create", "revision": null});
        assert!(run_named(&workspace, "write", args).await.is_err());
        assert_eq!(std::fs::read_to_string(&path)?, "changed by user");
        Ok(())
    }

    #[tokio::test]
    async fn a_command_runs_in_the_workspace_and_stops_at_the_deadline() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::write(directory.path().join("marker.txt"), "inside")?;
        #[cfg(windows)]
        let (read_marker, sleep) = ("Get-Content -Raw marker.txt", "Start-Sleep -Seconds 30");
        #[cfg(unix)]
        let (read_marker, sleep) = ("cat marker.txt", "sleep 30");
        let args = json!({"command": read_marker});
        let output = run_named(&workspace, SHELL.0, args).await?;
        let stdout = output.metadata["stdout"].as_str().unwrap_or_default();
        assert!(stdout.contains("inside"), "{}", output.metadata);
        assert_eq!(output.metadata["exit_code"], 0);
        assert_eq!(output.metadata["success"], true);
        let stopped = shell(&workspace, sleep, Duration::from_millis(300)).await;
        let error = stopped.unwrap_err().to_string();
        assert_eq!(error, "the command exceeded the 60 second limit");
        Ok(())
    }

    #[tokio::test]
    async fn a_search_reports_matches_and_a_read_numbers_its_lines() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::write(directory.path().join("notes.txt"), "one\ntwo\n")?;
        let args = json!({"pattern": "two"});
        let found = run_named(&workspace, "grep", args).await?;
        assert_eq!(found.metadata["entries"][0]["line"], 2);
        let listed = run_named(&workspace, "ls", json!({})).await?;
        assert!(listed.metadata["entries"].as_array().is_some());
        let args = json!({"path": "notes.txt", "offset": 2, "limit": 200});
        let read = run_named(&workspace, "read", args).await?;
        assert_eq!(read.metadata["text"], "two\n");
        assert_eq!(read.metadata["next_offset"], Value::Null);
        Ok(())
    }
}
