//! The one table of workspace tools.
//!
//! The desktop hands this table to the model and the host approves and runs it,
//! so both sides offer the same calls, read the same arguments and return the
//! same results.

use crate::{
    Browse, EditArgs, FindArgs, GrepArgs, OUTPUT_LIMIT, ReadArgs, Search, Workspace, WriteArgs,
    decode_bounded_image, glob, process,
};
use anyhow::{Context as _, Result, bail, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::{borrow::Cow, sync::Arc, time::Duration};

/// A hung command must not hold the caller, so every call is bounded.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest edge of a picture the workspace returns.
const EDGE: u32 = 1280;
/// Largest JPEG the workspace returns.
const JPEG_LIMIT: usize = 512 * 1024;

/// What a call acts on, declared by the tool beside its schema. A rule pattern
/// only ever sees the argument named here, never the argument's name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Subject {
    Path,
    Command,
}

impl Subject {
    /// The call argument this subject is read from.
    pub fn argument(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Command => "command",
        }
    }
}

/// How a tool runs once its call is approved.
#[derive(Clone, Copy, Debug)]
pub enum Run {
    /// Blocks on file work, so [`run`] moves it off the async thread.
    Files(fn(&Workspace, Value) -> Result<Output>),
    /// Runs one command line through [`crate::process`].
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
    /// Checks the arguments without running anything.
    check: fn(Value) -> Result<()>,
    run: Run,
}

impl Tool {
    /// Checks a call's arguments, so an invalid call can be refused before an
    /// approval is asked for it.
    pub fn validate(&self, arguments: &Map<String, Value>) -> Result<()> {
        (self.check)(Value::Object(arguments.clone()))
    }

    /// The text a call names for the argument this tool declares. A command is
    /// required, since a command is approved per command, and a path the call
    /// does not name is nothing to approve.
    pub fn subject_of(&self, arguments: &Map<String, Value>) -> Result<Option<String>> {
        match (self.subject, arguments.get(self.subject.argument())) {
            (Subject::Command, Some(Value::String(text))) => Ok(Some(text.clone())),
            (Subject::Command, _) => bail!("a command is required"),
            (Subject::Path, Some(Value::String(text))) => Ok(Some(text.clone())),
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
    /// A result that carries metadata alone, which is every tool but a read
    /// that found a picture.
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

// Declare each tool's schema, parser and runner together. A tool marked
// `(read_only)` changes nothing, so the host runs it without approval, and
// every tool declares what its call acts on here, beside it: a rule pattern and
// the card read the `path` argument a call names, which the host never guesses
// from the tool's name.
macro_rules! file_tool {
    (@read_only) => { false };
    (@read_only read_only) => { true };
    ($name:literal $(($read_only:ident))?: $title:literal, $description:literal, $args:ty, $run:ident) => {
        Tool {
            name: $name,
            title: $title,
            description: $description,
            read_only: file_tool!(@read_only $($read_only)?),
            subject: Subject::Path,
            schema: || schema::<$args>(),
            check: |arguments| parse::<$args>(arguments).map(|_| ()),
            run: Run::Files(|workspace, arguments| $run(workspace, &parse::<$args>(arguments)?)),
        }
    };
}

/// Every workspace tool, in the order both sides offer them.
pub fn tools() -> &'static [Tool] {
    static TOOLS: &[Tool] = &[
        file_tool! { "read" (read_only): "ファイルを読む", "Read text by line or a PNG, JPEG, GIF or WebP image.", ReadArgs, read },
        file_tool! { "write": "ファイルを作成・上書きする", "Create a UTF-8 file in an existing folder, or replace one whose revision was read.", WriteArgs, write },
        file_tool! { "edit": "ファイルの一部を書き換える", "Apply exact replacements in order. Each oldText must match exactly once. Save only if all replacements succeed.", EditArgs, edit },
        file_tool! { "grep" (read_only): "ファイル内の文字を検索する", "Search UTF-8 files for matching lines. Pattern is a Rust regular expression. Path defaults to the workspace.", GrepArgs, grep },
        file_tool! { "find" (read_only): "ファイルを名前で探す", "Find paths matching a glob, for example **/*.rs. Path defaults to the workspace.", FindArgs, find },
        file_tool! { "ls" (read_only): "フォルダーの中身を一覧する", "List a directory. Path defaults to the workspace.", Browse, list },
        SHELL_TOOL,
    ];
    TOOLS
}

/// The tool a call names.
pub fn tool(name: &str) -> Option<&'static Tool> {
    tools().iter().find(|tool| tool.name == name)
}

/// Runs one tool with the arguments a call named. File work blocks, so it runs
/// on the blocking pool; the shell runs on the async runtime and its child dies
/// with the future.
pub async fn run(workspace: &Arc<Workspace>, tool: &Tool, arguments: Value) -> Result<Output> {
    match tool.run {
        Run::Shell => shell(workspace, &command(arguments)?, COMMAND_TIMEOUT).await,
        Run::Files(run) => {
            let (workspace, run) = (workspace.clone(), run);
            tokio::task::spawn_blocking(move || run(&workspace, arguments)).await?
        }
    }
}

/// Decodes an image and encodes it as a JPEG within the frame limit.
pub fn encode_image(mut pixels: image::RgbImage) -> Result<Image> {
    let size = pixels.dimensions();
    let edge = size.0.max(size.1);
    if edge > EDGE {
        let scale = |v| (u64::from(v) * u64::from(EDGE) / u64::from(edge)).max(1) as u32;
        pixels = image::imageops::resize(
            &pixels,
            scale(size.0),
            scale(size.1),
            image::imageops::FilterType::Triangle,
        );
    }
    let (width, height) = pixels.dimensions();
    let mut jpeg = Vec::new();
    for quality in [75, 55, 35] {
        jpeg.clear();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality).encode(
            pixels.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgb8,
        )?;
        if jpeg.len() <= JPEG_LIMIT {
            break;
        }
    }
    ensure!(
        jpeg.len() <= JPEG_LIMIT,
        "picture exceeds the supported size"
    );
    Ok(Image {
        jpeg,
        width,
        height,
    })
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T> {
    serde_json::from_value(arguments).context("invalid workspace tool arguments")
}

/// The JSON schema of a tool's arguments, inline and without a meta schema so
/// it names what a call may carry.
fn schema<T: JsonSchema>() -> Value {
    schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.inline_subschemas = true;
            settings.meta_schema = None;
        })
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value()
}

/// Reads text by line, or decodes an image into a JPEG frame.
fn read(workspace: &Workspace, args: &ReadArgs) -> Result<Output> {
    // Only the bytes say whether the file is text or an image, so the read is
    // bounded once more for the text path.
    let bytes = workspace.load(&args.path)?;
    if image::guess_format(&bytes).is_ok_and(|format| format.can_read()) {
        let pixels = decode_bounded_image(&bytes)?.into_rgb8();
        return Ok(Output {
            metadata: json!({"path": args.path}),
            image: Some(encode_image(pixels)?),
        });
    }
    Output::json(workspace.read(args)?)
}

fn write(workspace: &Workspace, args: &WriteArgs) -> Result<Output> {
    Output::json(workspace.write(args)?)
}

fn edit(workspace: &Workspace, args: &EditArgs) -> Result<Output> {
    Output::json(workspace.edit(args)?)
}

fn grep(workspace: &Workspace, arguments: &GrepArgs) -> Result<Output> {
    let pattern = if arguments.literal {
        Cow::Owned(regex::escape(&arguments.pattern))
    } else {
        Cow::Borrowed(&arguments.pattern)
    };
    let regex = regex::RegexBuilder::new(&pattern)
        .case_insensitive(arguments.ignore_case)
        .build()?;
    let filter = arguments.glob.as_deref().map(glob).transpose()?;
    search(
        workspace,
        &arguments.browse,
        Search::Grep {
            regex: &regex,
            glob: filter.as_ref(),
        },
    )
}

fn find(workspace: &Workspace, arguments: &FindArgs) -> Result<Output> {
    let pattern = glob(&arguments.pattern)?;
    search(workspace, &arguments.browse, Search::Find(&pattern))
}

fn list(workspace: &Workspace, browse: &Browse) -> Result<Output> {
    search(workspace, browse, Search::List)
}

fn search(workspace: &Workspace, browse: &Browse, search: Search<'_>) -> Result<Output> {
    Output::json(workspace.search(browse, search)?)
}

#[derive(Deserialize, JsonSchema)]
struct ShellArgs {
    /// The command line to run inside the workspace.
    command: String,
}

#[cfg(windows)]
const SHELL: &str = "powershell";
#[cfg(windows)]
const PROGRAM: &str = "powershell.exe";
#[cfg(windows)]
const DESCRIPTION: &str = "Run a PowerShell command inside the workspace. Every command is \
                           visible to the host and passes the approval boundary.";

#[cfg(not(windows))]
const SHELL: &str = "bash";
#[cfg(not(windows))]
const PROGRAM: &str = "bash";
#[cfg(not(windows))]
const DESCRIPTION: &str = "Run a bash command inside the workspace. Every command is visible to \
                           the host and passes the approval boundary.";

/// The platform shell is approved per command, so its `command` argument is the
/// subject a rule pattern sees.
const SHELL_TOOL: Tool = Tool {
    name: SHELL,
    title: "作業フォルダーでコマンドを実行する",
    description: DESCRIPTION,
    read_only: false,
    subject: Subject::Command,
    schema: shell_schema,
    check: shell_check,
    run: Run::Shell,
};

fn shell_schema() -> Value {
    schema::<ShellArgs>()
}

fn shell_check(arguments: Value) -> Result<()> {
    command(arguments).map(|_| ())
}

/// The command a call runs, which must not be blank.
fn command(arguments: Value) -> Result<String> {
    let ShellArgs { command } = parse(arguments)?;
    ensure!(!command.trim().is_empty(), "a command is required");
    Ok(command)
}

async fn shell(workspace: &Workspace, command: &str, timeout: Duration) -> Result<Output> {
    let mut prepared = process::prepare(PROGRAM, Some(workspace.path()));
    arguments(&mut prepared, command);
    // `output_bounded` owns a `KillOnDrop` child, so a dropped run takes the
    // whole group or job down and reaps it.
    let output = match tokio::time::timeout(
        timeout,
        process::output_bounded(prepared, OUTPUT_LIMIT),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => bail!("the command exceeded the 60 second limit"),
    };
    Ok(json!({
        "success": output.status.success(),
        "exit_code": output.status.code(),
        "stdout": output.stdout_text(),
        "stderr": output.stderr_text(),
        "truncated": output.truncated,
    })
    .into())
}

#[cfg(windows)]
fn arguments(child: &mut tokio::process::Command, command: &str) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    // `-EncodedCommand` takes UTF-16LE, which keeps quoting out of the way.
    let script = format!("[Console]::OutputEncoding = [Text.UTF8Encoding]::new(); {command}");
    let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    child
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(STANDARD.encode(encoded));
}

#[cfg(not(windows))]
fn arguments(child: &mut tokio::process::Command, command: &str) {
    child.args(["--noprofile", "--norc", "-c", command]);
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

    fn write_args(path: &str, content: &str, revision: Option<&str>) -> Value {
        json!({"path": path, "content": content, "revision": revision})
    }

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    /// Each tool declares a name, the card's title, what its call acts on and a
    /// schema naming that argument, and only the shell runs a command.
    #[test]
    fn every_tool_declares_its_title_subject_and_schema() {
        let expected = [
            ("read", "ファイルを読む", true, Subject::Path),
            ("write", "ファイルを作成・上書きする", false, Subject::Path),
            ("edit", "ファイルの一部を書き換える", false, Subject::Path),
            ("grep", "ファイル内の文字を検索する", true, Subject::Path),
            ("find", "ファイルを名前で探す", true, Subject::Path),
            ("ls", "フォルダーの中身を一覧する", true, Subject::Path),
            (
                SHELL,
                "作業フォルダーでコマンドを実行する",
                false,
                Subject::Command,
            ),
        ];
        assert_eq!(tools().len(), expected.len());
        for (tool, (name, title, read_only, path)) in tools().iter().zip(expected) {
            assert_eq!(tool.name, name);
            assert_eq!(tool.title, title);
            assert_eq!(tool.read_only, read_only);
            assert_eq!(tool.subject, path);
            let schema = (tool.schema)();
            assert!(
                schema["properties"].get(tool.subject.argument()).is_some(),
                "{name} names an argument its schema has"
            );
        }
    }

    /// A command is approved per command, so a call that names none, or a blank
    /// one, is refused before an approval could be asked for it.
    #[test]
    fn a_command_must_be_named_and_not_blank() {
        let shell = tool(SHELL).expect("the platform shell");
        for arguments in [json!({}), json!({"command": ""}), json!({"command": "  "})] {
            assert!(shell.validate(&object(arguments)).is_err());
        }
        for arguments in [json!({}), json!({"command": 7})] {
            assert!(
                shell.subject_of(&object(arguments)).is_err(),
                "a command is what the card is bound to"
            );
        }
        let named = object(json!({"command": "cargo test"}));
        assert!(shell.validate(&named).is_ok());
        assert_eq!(
            shell.subject_of(&named).ok().flatten().as_deref(),
            Some("cargo test")
        );
        // A path the call does not name is nothing to approve, and an argument
        // the schema does not have is refused.
        let read = tool("read").expect("read");
        assert_eq!(read.subject_of(&Map::new()).ok().flatten(), None);
        assert!(read.validate(&Map::new()).is_err());
        let path = object(json!({"path": "notes.md"}));
        assert_eq!(
            read.subject_of(&path).ok().flatten().as_deref(),
            Some("notes.md")
        );
    }

    #[tokio::test]
    async fn a_read_of_an_image_returns_a_picture() -> Result<()> {
        let (directory, workspace) = workspace()?;
        image::RgbImage::new(2, 3).save(directory.path().join("tiny.png"))?;
        let output = run_named(&workspace, "read", json!({"path": "tiny.png"})).await?;
        assert_eq!(output.metadata, json!({"path": "tiny.png"}));
        let picture = output.image.expect("an image read must carry a picture");
        assert_eq!((picture.width, picture.height), (2, 3));
        assert!(picture.jpeg.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[tokio::test]
    async fn a_write_requires_the_revision_that_was_read() -> Result<()> {
        let (directory, workspace) = workspace()?;
        run_named(&workspace, "write", write_args("notes.md", "before", None)).await?;
        let read = run_named(&workspace, "read", json!({"path": "notes.md"})).await?;
        let revision = read.metadata["revision"].as_str().expect("a revision");
        let revision = revision.to_owned();
        std::fs::write(directory.path().join("notes.md"), "changed by user")?;
        let stale = run_named(
            &workspace,
            "write",
            write_args("notes.md", "overwrite", Some(&revision)),
        )
        .await;
        assert_eq!(
            stale.map(|_| ()).unwrap_err().to_string(),
            "file contents changed since the last read"
        );
        assert!(
            run_named(&workspace, "write", write_args("notes.md", "create", None))
                .await
                .is_err(),
            "an existing file is never replaced without its revision"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.md"))?,
            "changed by user"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_command_runs_inside_the_workspace_root() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::write(directory.path().join("marker.txt"), "inside")?;
        #[cfg(windows)]
        let command = "Get-Content -Raw marker.txt";
        #[cfg(unix)]
        let command = "cat marker.txt";
        let output = run_named(&workspace, SHELL, json!({"command": command})).await?;
        assert!(
            output.metadata["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("inside"),
            "{}",
            output.metadata
        );
        assert_eq!(output.metadata["exit_code"], 0);
        assert_eq!(output.metadata["success"], true);
        Ok(())
    }

    #[tokio::test]
    async fn a_command_is_stopped_at_the_deadline() -> Result<()> {
        let (_directory, workspace) = workspace()?;
        #[cfg(windows)]
        let command = "Start-Sleep -Seconds 30";
        #[cfg(unix)]
        let command = "sleep 30";
        let stopped = shell(&workspace, command, Duration::from_millis(300)).await;
        assert_eq!(
            stopped.map(|_| ()).unwrap_err().to_string(),
            "the command exceeded the 60 second limit"
        );
        Ok(())
    }

    /// Every tool but a read of text is a change: the table is what the host
    /// reads to decide whether a person is asked.
    #[tokio::test]
    async fn a_search_reports_matches_and_a_read_numbers_its_lines() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::write(directory.path().join("notes.txt"), "one\ntwo\n")?;
        let found = run_named(&workspace, "grep", json!({"pattern": "two"})).await?;
        assert_eq!(found.metadata["entries"][0]["line"], 2);
        let listed = run_named(&workspace, "ls", json!({})).await?;
        assert!(listed.metadata["entries"].as_array().is_some());
        let read = run_named(
            &workspace,
            "read",
            json!({"path": "notes.txt", "offset": 2, "limit": 200}),
        )
        .await?;
        assert_eq!(read.metadata["text"], "two\n");
        assert_eq!(read.metadata["next_offset"], Value::Null);
        Ok(())
    }
}
