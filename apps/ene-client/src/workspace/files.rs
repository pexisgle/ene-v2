//! The file tools the desktop hands to the model.
//!
//! Every path check, bounded read, atomic save and search runs inside
//! `ene_workspace`. This module only adapts the JSON arguments to its types and
//! turns an image read into a JPEG frame for the host.

use super::{Output, shell};
use anyhow::{Context as _, Result, bail};
use ene_rpc as w;
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

pub(crate) struct Workspace {
    inner: ene_workspace::Workspace,
    binding: String,
}

/// The heading the folder's tools are listed under.
pub(super) const SOURCE: &str = "作業フォルダー";

#[derive(Deserialize, JsonSchema)]
struct Request<T> {
    /// Copy the selected workspace identifier exactly.
    workspace: String,
    #[serde(flatten)]
    tool: T,
}

struct FileTool {
    name: &'static str,
    spec: fn(&Workspace) -> w::Capability,
    run: fn(&Workspace, Value) -> Result<Output>,
}

// Declare each tool's advertised schema and parser together. A tool marked
// `(read_only)` changes nothing, so the host runs it without approval, and
// every tool's subject is declared here, beside it: a rule pattern and the card
// read the `path` argument a call names, which the host never guesses from its
// name.
macro_rules! file_tools {
    (@read_only) => { false };
    (@read_only read_only) => { true };
    ($prefix:literal; $($name:literal $(($read_only:ident))?: $args:ty, $title:literal, $description:literal, $run:expr;)+) => {
        pub(crate) const PREFIX: &str = $prefix;
        const FILE_TOOLS: &[FileTool] = &[$(FileTool {
            name: concat!($prefix, $name),
            // The tools of the folder are the person's to grant, and what they
            // come to is the folder this desktop opened.
            spec: |workspace| w::Capability {
                read_only: file_tools!(@read_only $($read_only)?),
                default_granted: true,
                subjects: vec![w::CapabilitySubject {
                    argument: "path".into(),
                    kind: w::SubjectKind::Path.into(),
                    ..Default::default()
                }],
                ..workspace.spec::<$args>($name, $title, $description)
            },
            run: |workspace, input| ($run)(workspace, &workspace.arguments::<$args>(input)?),
        }),+];
    };
}

file_tools! {
    "work.";
    "read" (read_only): ene_workspace::ReadArgs, "ファイルを読む", "Read text by line or a PNG, JPEG, GIF or WebP image.",
        Workspace::read;
    "write": ene_workspace::WriteArgs, "ファイルを作成・上書きする", "Create a UTF-8 file in an existing folder, or replace one whose revision was read.",
        Workspace::write;
    "edit": ene_workspace::EditArgs, "ファイルの一部を書き換える", "Apply exact replacements in order. Each oldText must match exactly once. Save only if all replacements succeed.",
        Workspace::edit;
    "grep" (read_only): ene_workspace::GrepArgs, "ファイル内の文字を検索する", "Search UTF-8 files for matching lines. Pattern is a Rust regular expression. Path defaults to the workspace.",
        Workspace::grep;
    "find" (read_only): ene_workspace::FindArgs, "ファイルを名前で探す", "Find paths matching a glob, for example **/*.rs. Path defaults to the workspace.",
        Workspace::find;
    "ls" (read_only): ene_workspace::Browse, "フォルダーの中身を一覧する", "List a directory. Path defaults to the workspace.",
        Workspace::list;
}

impl Workspace {
    pub(crate) fn probe(configured: Option<&Path>) -> Option<Self> {
        let root = match configured {
            Some(path) => path.to_owned(),
            None => match std::env::var_os("ENE_DESKTOP_WORKSPACE") {
                Some(path) => PathBuf::from(path),
                None => directories::UserDirs::new()?.desktop_dir()?.to_owned(),
            },
        };
        Self::open(&root).ok()
    }

    pub(crate) fn open(root: &Path) -> Result<Self> {
        let inner = ene_workspace::Workspace::open(root)?;
        let binding = hex::encode(Sha256::digest(inner.path().as_os_str().as_encoded_bytes()));
        Ok(Self { inner, binding })
    }

    pub(crate) fn path(&self) -> &Path {
        self.inner.path()
    }

    pub(crate) fn specs(&self) -> Vec<w::Capability> {
        let mut specs: Vec<_> = FILE_TOOLS.iter().map(|tool| (tool.spec)(self)).collect();
        specs.push(shell::spec(self));
        specs
    }

    /// The declaration of one tool of the folder, under its own heading.
    pub(super) fn spec<T: JsonSchema>(
        &self,
        name: &str,
        title: &str,
        description: &str,
    ) -> w::Capability {
        let mut schema = crate::network::capability_schema::<Request<T>>();
        schema["properties"]["workspace"]["const"] = json!(self.binding);
        schema["additionalProperties"] = json!(false);
        w::Capability {
            name: format!("{PREFIX}{name}"),
            title: title.into(),
            source: SOURCE.into(),
            schema_json: schema.to_string(),
            description: description.into(),
            ..Default::default()
        }
    }

    pub(crate) async fn run(
        self: std::sync::Arc<Self>,
        capability: &str,
        input: Value,
    ) -> Result<Output> {
        if shell::owns(capability) {
            return shell::run_shell(&self, input).await;
        }
        let tool = FILE_TOOLS
            .iter()
            .find(|tool| tool.name == capability)
            .context("unknown workspace tool")?;
        tokio::task::spawn_blocking(move || (tool.run)(&self, input)).await?
    }

    pub(super) fn arguments<T: DeserializeOwned>(&self, input: Value) -> Result<T> {
        let request: Request<T> =
            serde_json::from_value(input).context("invalid workspace tool arguments")?;
        if request.workspace != self.binding {
            bail!("the workspace has changed");
        }
        Ok(request.tool)
    }

    /// Reads text by line, or decodes an image into a JPEG frame.
    fn read(&self, args: &ene_workspace::ReadArgs) -> Result<Output> {
        // Only the bytes say whether the file is text or an image, so the read
        // is bounded once more for the text path.
        let bytes = self.inner.load(&args.path)?;
        if image::guess_format(&bytes).is_ok_and(|format| format.can_read()) {
            let image = ene_workspace::decode_bounded_image(&bytes)?.into_rgb8();
            return Ok(Output {
                metadata: json!({"path": args.path}),
                frame: Some(crate::computer::encode(image)?),
            });
        }
        Ok(serde_json::to_value(self.inner.read(args)?)?.into())
    }

    fn write(&self, args: &ene_workspace::WriteArgs) -> Result<Output> {
        Ok(serde_json::to_value(self.inner.write(args)?)?.into())
    }

    fn edit(&self, args: &ene_workspace::EditArgs) -> Result<Output> {
        Ok(serde_json::to_value(self.inner.edit(args)?)?.into())
    }

    fn grep(&self, arguments: &ene_workspace::GrepArgs) -> Result<Output> {
        let pattern = if arguments.literal {
            Cow::Owned(regex::escape(&arguments.pattern))
        } else {
            Cow::Borrowed(&arguments.pattern)
        };
        let regex = regex::RegexBuilder::new(&pattern)
            .case_insensitive(arguments.ignore_case)
            .build()?;
        let filter = arguments
            .glob
            .as_deref()
            .map(ene_workspace::glob)
            .transpose()?;
        self.search(
            &arguments.browse,
            ene_workspace::Search::Grep {
                regex: &regex,
                glob: filter.as_ref(),
            },
        )
    }

    fn find(&self, arguments: &ene_workspace::FindArgs) -> Result<Output> {
        let pattern = ene_workspace::glob(&arguments.pattern)?;
        self.search(&arguments.browse, ene_workspace::Search::Find(&pattern))
    }

    fn list(&self, browse: &ene_workspace::Browse) -> Result<Output> {
        self.search(browse, ene_workspace::Search::List)
    }

    fn search(
        &self,
        browse: &ene_workspace::Browse,
        search: ene_workspace::Search<'_>,
    ) -> Result<Output> {
        Ok(serde_json::to_value(self.inner.search(browse, search)?)?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{num::NonZeroUsize, sync::Arc};

    fn read_args(path: &str) -> ene_workspace::ReadArgs {
        ene_workspace::ReadArgs {
            path: PathBuf::from(path),
            offset: NonZeroUsize::MIN,
            limit: NonZeroUsize::MAX,
        }
    }

    fn write_args(path: &str, content: &str, revision: Option<&str>) -> ene_workspace::WriteArgs {
        ene_workspace::WriteArgs {
            path: PathBuf::from(path),
            content: content.into(),
            revision: revision.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn workspace_image_is_returned_as_a_frame() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        image::RgbImage::new(2, 3).save(dir.path().join("tiny.png"))?;
        let workspace = Arc::new(Workspace::open(dir.path())?);
        let args = json!({"workspace":workspace.binding, "path":"tiny.png"});
        let output = workspace.run("work.read", args).await?;
        assert_eq!(output.metadata, json!({"path":"tiny.png"}));
        let frame = output.frame.expect("image read must carry a frame");
        assert_eq!((frame.width, frame.height), (2, 3));
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn workspace_write_requires_the_revision_that_was_read() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        workspace.write(&write_args("notes.md", "before", None))?;
        let read = workspace.read(&read_args("notes.md"))?;
        let revision = read.metadata["revision"].as_str().expect("file revision");
        std::fs::write(directory.path().join("notes.md"), "changed by user")?;
        assert_eq!(
            workspace
                .write(&write_args("notes.md", "overwrite", Some(revision)))
                .unwrap_err()
                .to_string(),
            "file contents changed since the last read"
        );
        assert!(
            workspace
                .write(&write_args("notes.md", "create", None))
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.md"))?,
            "changed by user"
        );
        Ok(())
    }

    /// The subject a tool declares names an argument its own schema has, or the
    /// host refuses the whole declaration and the desktop loses every tool it
    /// offered. Nothing on the host reads an argument's name instead.
    fn declares(spec: &w::Capability, argument: &str, kind: w::SubjectKind) -> Result<()> {
        let schema: Value = serde_json::from_str(&spec.schema_json)?;
        let declared = spec.subjects.first().context("a declared subject")?;
        assert_eq!(spec.subjects.len(), 1, "{}", spec.name);
        assert_eq!(declared.argument, argument, "{}", spec.name);
        assert_eq!(declared.kind.as_known(), Some(kind), "{}", spec.name);
        assert!(
            schema["properties"].get(argument).is_some(),
            "{} names an argument its schema has",
            spec.name
        );
        Ok(())
    }

    /// Every tool the desktop offers declares what its call acts on: each file
    /// tool its `path`, and the shell its `command`, which a rule approves per
    /// command.
    #[test]
    fn every_workspace_tool_declares_the_argument_it_acts_on() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        for tool in FILE_TOOLS {
            declares(&(tool.spec)(&workspace), "path", w::SubjectKind::Path)?;
        }
        let shell = shell::spec(&workspace);
        assert!(shell::owns(&shell.name));
        declares(&shell, "command", w::SubjectKind::Command)
    }
}
