#![forbid(unsafe_code)]

//! Bounded, capability-scoped access to one workspace directory.
//!
//! Every path is validated before it is resolved, every directory component is
//! opened without following symlinks, and every read, write and search is
//! bounded in size and time. The host and the desktop share this crate so both
//! sides of the approval boundary enforce the same rules.

pub mod picture;
mod search;
pub mod tools;

pub use search::{Browse, FindArgs, GrepArgs, Pattern, Search, SearchEntry, SearchOutput};

use anyhow::{Context as _, Result, bail, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _, OpenOptionsSyncExt as _};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use cap_tempfile::TempFile;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    ffi::OsString,
    io::{self, Read as _, Write as _},
    num::NonZeroUsize,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Largest file the workspace will read or write.
const FILE_LIMIT: usize = 4 * 1024 * 1024;
/// Largest single tool result the workspace will return.
const OUTPUT_LIMIT: usize = 24 * 1024;
/// Most results one search will report.
const MAX_RESULTS: NonZeroUsize = NonZeroUsize::new(500).unwrap();

/// The byte range of a single nonempty match, counting overlapping occurrences.
fn unique_edit_range(text: &str, old: &str) -> Option<Range<usize>> {
    if old.is_empty() {
        return None;
    }
    let start = text.find(old)?;
    (text.rfind(old) == Some(start)).then_some(start..start + old.len())
}

/// The digest a caller must quote to change a file it has already read.
pub fn revision(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Reject any path that could leave the workspace or name a protected file.
fn safe_path(path: &Path) -> Result<()> {
    ensure!(!path.as_os_str().is_empty(), "path missing");
    for component in path.components() {
        let name = match component {
            Component::CurDir => continue,
            Component::Normal(name) => name,
            // `..`, a root, a drive prefix or a UNC share all leave the workspace.
            _ => bail!("use a workspace relative path"),
        };
        let name = name.to_string_lossy().to_ascii_lowercase();
        ensure!(!is_protected(&name), "protected workspace path");
    }
    Ok(())
}

/// `.git`, dotenv files, in-flight temporary files, private keys and any stream
/// name (`:` in NTFS opens an alternate data stream).
///
/// A name ending in a dot or a space is refused on every system, not only on
/// Windows where it opens as the name without it: `server.pem.` must never reach
/// the `server.pem` this refuses.
fn is_protected(name: &str) -> bool {
    name.ends_with(['.', ' '])
        || name.contains(':')
        || name == ".git"
        || name.starts_with(".env")
        || name.starts_with(".ene-")
        || name.ends_with(".pem")
        || name.ends_with(".key")
}

/// Open the directory that holds `path` without following a single symlink.
fn open_parent(dir: &Dir, path: &Path) -> Result<(Dir, OsString)> {
    let mut cursor = dir.try_clone()?;
    if let Some(parent) = path.parent() {
        for component in parent.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => cursor = cursor.open_dir_nofollow(name)?,
                _ => bail!("use a workspace relative path"),
            }
        }
    }
    Ok((
        cursor,
        path.file_name()
            .context("workspace file name missing")?
            .to_owned(),
    ))
}

/// A workspace opened once and reused for every tool call.
#[derive(Debug)]
pub struct Workspace {
    root: PathBuf,
    dir: Dir,
    edits: Mutex<()>,
}

impl Workspace {
    pub fn open(root: &Path) -> Result<Self> {
        ensure!(!root.as_os_str().is_empty(), "workspace path is empty");
        let root = root.canonicalize()?;
        let dir = Dir::open_ambient_dir(&root, ambient_authority())?;
        Ok(Self {
            root,
            dir,
            edits: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Read a regular file through the capability, bounded by [`FILE_LIMIT`].
    pub fn load(&self, path: &Path) -> Result<Vec<u8>> {
        safe_path(path)?;
        let (dir, name) = open_parent(&self.dir, path)?;
        read_named(&dir, Path::new(&name))
    }

    pub fn read(&self, args: &ReadArgs) -> Result<ReadOutput> {
        let bytes = self.load(&args.path)?;
        let text = text(&bytes)?;
        let offset = args.offset.get();
        let mut lines = text.split_inclusive('\n').skip(offset - 1).peekable();
        let mut content = String::new();
        let mut next_line = offset;
        for _ in 0..args.limit.min(MAX_RESULTS).get() {
            let Some(&line) = lines.peek() else { break };
            if content.len() + line.len() > OUTPUT_LIMIT {
                ensure!(
                    !content.is_empty(),
                    "line exceeds the output limit. Use grep to inspect part of it."
                );
                break;
            }
            content.push_str(line);
            lines.next();
            next_line += 1;
        }
        Ok(ReadOutput {
            path: display(&args.path),
            text: content,
            revision: revision(&bytes),
            next_offset: lines.peek().map(|_| next_line),
        })
    }

    /// Create a file, or replace one whose exact revision the caller quoted.
    pub fn write(&self, args: &WriteArgs) -> Result<Written> {
        let _guard = self.edits();
        let previous = match &args.revision {
            Some(expected) => {
                let previous = self.load(&args.path)?;
                ensure!(
                    revision(&previous) == *expected,
                    "file contents changed since the last read"
                );
                Some(previous)
            }
            None => None,
        };
        self.save(&args.path, &args.content, previous.as_deref())?;
        Ok(Written {
            path: display(&args.path),
            bytes: args.content.len(),
        })
    }

    /// Apply exact replacements in order and save them atomically.
    pub fn edit(&self, args: &EditArgs) -> Result<Written> {
        ensure!(!args.edits.is_empty(), "edits must be a nonempty array");
        let _guard = self.edits();
        let previous = self.load(&args.path)?;
        ensure!(
            revision(&previous) == args.revision,
            "file contents changed since the last read"
        );
        let mut content = text(&previous)?.to_owned();
        for edit in &args.edits {
            let range = unique_edit_range(&content, &edit.old_text)
                .context("oldText must be nonempty and match exactly once")?;
            ensure!(
                content.len() - edit.old_text.len() + edit.new_text.len() <= FILE_LIMIT,
                "file exceeds the 4 MiB limit"
            );
            content.replace_range(range, &edit.new_text);
        }
        self.save(&args.path, &content, Some(&previous))?;
        Ok(Written {
            path: display(&args.path),
            bytes: content.len(),
        })
    }

    fn edits(&self) -> MutexGuard<'_, ()> {
        self.edits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// New files are exclusive; edits go through a temporary file that replaces
    /// the destination only after the approved revision is re-checked on disk.
    fn save(&self, path: &Path, content: &str, previous: Option<&[u8]>) -> Result<()> {
        safe_path(path)?;
        ensure!(content.len() <= FILE_LIMIT, "file exceeds the 4 MiB limit");
        let (dir, name) = open_parent(&self.dir, path)?;
        let existing = dir.symlink_metadata(&name);
        if let Some(previous) = previous {
            let permissions = match existing {
                Ok(meta) if meta.is_file() => meta.permissions(),
                Ok(_) => bail!("refusing to replace a directory or link"),
                Err(error) => return Err(error.into()),
            };
            let mut temp = TempFile::new(&dir)?;
            let file = temp.as_file_mut();
            file.write_all(content.as_bytes())?;
            file.set_permissions(permissions)?;
            file.sync_all()?;
            ensure!(
                read_named(&dir, Path::new(&name))? == previous,
                "workspace file changed"
            );
            return Ok(temp.replace(&name)?);
        }
        match existing {
            Ok(_) => bail!("refusing to replace an existing entry"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut created = dir.open_with(&name, OpenOptions::new().write(true).create_new(true))?;
        let outcome = created
            .write_all(content.as_bytes())
            .and_then(|()| created.sync_all());
        if let Err(error) = outcome {
            drop(created);
            drop(dir.remove_file(&name));
            return Err(error.into());
        }
        Ok(())
    }
}

/// Open a regular file without following a link.
fn open_regular(dir: &Dir, name: &Path) -> Result<cap_std::fs::File> {
    let file = dir.open_with(
        name,
        OpenOptions::new()
            .read(true)
            .follow(FollowSymlinks::No)
            // A named pipe swapped in after the metadata check must not block.
            .nonblock(true),
    )?;
    ensure!(file.metadata()?.is_file(), "regular text file required");
    Ok(file)
}

fn read_named(dir: &Dir, name: &Path) -> Result<Vec<u8>> {
    let mut file = open_regular(dir, name)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FILE_LIMIT, "file exceeds the 4 MiB limit");
    Ok(bytes)
}

fn text(bytes: &[u8]) -> Result<&str> {
    ensure!(!bytes.contains(&0), "file is binary");
    std::str::from_utf8(bytes).context("file is not UTF-8")
}

fn display(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        text.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        text.into_owned()
    }
}

fn first_line() -> NonZeroUsize {
    NonZeroUsize::MIN
}

fn max_results() -> NonZeroUsize {
    MAX_RESULTS
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// Path relative to the workspace, using / between components.
    pub path: PathBuf,
    #[serde(default = "first_line")]
    pub offset: NonZeroUsize,
    #[serde(default = "max_results")]
    #[schemars(range(max = MAX_RESULTS.get()))]
    pub limit: NonZeroUsize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteArgs {
    /// Path relative to the workspace, using / between components.
    pub path: PathBuf,
    pub content: String,
    /// Content revision from read. Omit to create a new file.
    pub revision: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditArgs {
    /// Path relative to the workspace, using / between components.
    pub path: PathBuf,
    #[schemars(length(min = 1))]
    pub edits: Vec<Edit>,
    /// Content revision from read.
    pub revision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Edit {
    #[schemars(length(min = 1))]
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Serialize)]
pub struct ReadOutput {
    pub path: String,
    pub text: String,
    pub revision: String,
    pub next_offset: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Written {
    pub path: String,
    pub bytes: usize,
}

#[cfg(test)]
mod testing {
    use super::*;

    /// A folder of its own to work in.
    pub(crate) fn workspace() -> Result<(tempfile::TempDir, Workspace)> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        Ok((directory, workspace))
    }

    /// Writes a file of the folder, with the folders above it.
    pub(crate) fn put_file(
        directory: &tempfile::TempDir,
        path: &str,
        content: impl AsRef<[u8]>,
    ) -> Result<()> {
        let full = directory.path().join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(full, content)?;
        Ok(())
    }

    /// Makes `path` in the folder a symbolic link to `target`.
    pub(crate) fn link(directory: &tempfile::TempDir, target: &Path, path: &str) -> Result<()> {
        let link = directory.path().join(path);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link)?;
        #[cfg(windows)]
        {
            let made = if target.is_dir() {
                std::os::windows::fs::symlink_dir(target, &link)
            } else {
                std::os::windows::fs::symlink_file(target, &link)
            };
            made.context("a link on Windows needs Developer Mode")?;
        }
        Ok(())
    }

    /// A browse of `path` with the default limit.
    pub(crate) fn browse(path: &str) -> Browse {
        Browse {
            path: PathBuf::from(path),
            limit: max_results(),
        }
    }

    /// Read arguments for `path` with the defaults.
    pub(crate) fn read(path: &str) -> ReadArgs {
        ReadArgs {
            path: PathBuf::from(path),
            offset: first_line(),
            limit: max_results(),
        }
    }

    /// Write arguments for `path` with `content` and an optional revision.
    pub(crate) fn write(path: &str, content: &str, revision: Option<&str>) -> WriteArgs {
        WriteArgs {
            path: PathBuf::from(path),
            content: content.into(),
            revision: revision.map(str::to_owned),
        }
    }

    /// Edit arguments replacing `old` with `new` at `revision`.
    pub(crate) fn edit(path: &str, old: &str, new: &str, revision: &str) -> EditArgs {
        EditArgs {
            path: PathBuf::from(path),
            edits: vec![Edit {
                old_text: old.into(),
                new_text: new.into(),
            }],
            revision: revision.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    #[test]
    fn edits_require_one_nonempty_match_including_overlaps() {
        assert_eq!(unique_edit_range("アイウ", "イ"), Some(3..6));
        for (text, old) in [
            ("aaa", "aa"),
            ("あああ", "ああ"),
            ("aa", "a"),
            ("a", "b"),
            ("", ""),
        ] {
            assert_eq!(unique_edit_range(text, old), None);
        }
    }

    #[test]
    fn protected_paths_are_refused_and_relative_paths_are_allowed() {
        for path in [
            "",
            "../outside",
            "a/../../outside",
            "/etc/hosts",
            r"C:\Windows\win.ini",
            "C:notes.txt",
            #[cfg(windows)]
            r"\\server\share\x",
            ".git/config",
            ".env",
            ".env.local",
            ".envrc",
            ".ene-1234",
            "secrets.pem",
            "secrets.key",
            "notes.txt:stream",
            "sub/notes.PEM",
            // Windows opens `server.pem.` and `server.pem ` as `server.pem`.
            "server.pem.",
            "server.pem ",
            "a/notes.txt.",
            "a/notes.txt ",
        ] {
            assert!(
                safe_path(Path::new(path)).is_err(),
                "{path} must be refused"
            );
        }
        for path in [".", "./a", "notes.txt", "a/b/c.txt", "./a/./b"] {
            assert!(safe_path(Path::new(path)).is_ok(), "{path} must be allowed");
        }
    }

    #[test]
    fn dotenv_and_git_files_are_never_read_even_when_they_exist() -> Result<()> {
        let (directory, workspace) = workspace()?;
        put_file(&directory, ".env", "TOKEN=secret")?;
        put_file(&directory, ".git/config", "[core]")?;
        for path in [".env", ".git/config"] {
            assert!(workspace.load(Path::new(path)).is_err(), "{path} must fail");
        }
        Ok(())
    }

    /// A link out of the workspace is never followed, whether it names a file
    /// or a folder.
    #[test]
    fn symlinks_out_of_the_workspace_are_never_followed() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = tempfile::tempdir()?;
        put_file(&outside, "secret.txt", "x")?;
        link(&directory, &outside.path().join("secret.txt"), "outside")?;
        assert!(workspace.load(Path::new("outside")).is_err());
        link(&directory, outside.path(), "linked")?;
        assert!(workspace.load(Path::new("linked/secret.txt")).is_err());
        Ok(())
    }

    #[test]
    fn atomic_edit_replaces_the_file_and_checks_the_revision() -> Result<()> {
        let (directory, workspace) = workspace()?;
        workspace.write(&write("notes.txt", "one\ntwo\n", None))?;
        let read = workspace.read(&read("notes.txt"))?;
        let edited = workspace.edit(&edit("notes.txt", "two", "three", &read.revision))?;
        assert_eq!(edited.bytes, "one\nthree\n".len());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt"))?,
            "one\nthree\n"
        );
        let stale = workspace.edit(&edit("notes.txt", "three", "four", &read.revision));
        assert_eq!(
            stale.unwrap_err().to_string(),
            "file contents changed since the last read"
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt"))?,
            "one\nthree\n"
        );
        Ok(())
    }

    #[test]
    fn write_refuses_to_clobber_and_edit_requires_one_match() -> Result<()> {
        let (_directory, workspace) = workspace()?;
        workspace.write(&write("notes.txt", "a", None))?;
        assert!(workspace.write(&write("notes.txt", "b", None)).is_err());
        let read = workspace.read(&read("notes.txt"))?;
        let ambiguous = workspace.edit(&edit("notes.txt", "missing", "x", &read.revision));
        assert!(ambiguous.is_err());
        Ok(())
    }

    /// A file created without a revision is a file the workspace creates, so it
    /// is held to the names every other tool refuses: `.env`, a hook of `.git`
    /// and a private key are refused instead of written.
    #[test]
    fn a_new_file_is_held_to_the_names_the_workspace_refuses() -> Result<()> {
        let (directory, workspace) = workspace()?;
        for path in [".env", ".env.local", ".git/hooks/x", "keys/server.pem"] {
            assert!(
                workspace.write(&write(path, "x", None)).is_err(),
                "{path} must be refused"
            );
        }
        assert!(!directory.path().join(".env").exists());
        assert!(!directory.path().join(".git").exists());
        assert!(!directory.path().join("keys").exists());
        // A name the workspace writes is still written.
        workspace.write(&write("notes.txt", "a", None))?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt"))?,
            "a"
        );
        Ok(())
    }

    #[test]
    fn read_paginates_when_multiple_lines_exceed_output_limit() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let line = format!("{}\n", "a".repeat(OUTPUT_LIMIT / 2 + 16));
        put_file(&directory, "long.txt", format!("{line}{line}"))?;
        let first = workspace.read(&read("long.txt"))?;
        assert_eq!(first.text, line);
        assert_eq!(first.next_offset, Some(2));
        let second = workspace.read(&ReadArgs {
            offset: NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN),
            ..read("long.txt")
        })?;
        assert_eq!(second.text, line);
        assert_eq!(second.next_offset, None);
        Ok(())
    }
}
