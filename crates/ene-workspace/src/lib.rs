#![forbid(unsafe_code)]

//! Bounded, capability-scoped access to one workspace directory.
//!
//! Every path is validated before it is resolved, every directory component is
//! opened without following symlinks, and every read, write and search is
//! bounded in size and time. The host and the desktop share this crate so both
//! sides of the approval boundary enforce the same rules.

pub mod process;
pub mod tools;

use anyhow::{Context as _, Result, bail, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _, OpenOptionsSyncExt as _};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use cap_tempfile::TempFile;
use globset::{GlobBuilder, GlobMatcher};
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
pub const FILE_LIMIT: usize = 4 * 1024 * 1024;
/// Largest image the workspace will decode.
const IMAGE_LIMIT: usize = 512 * 1024;
/// Largest single tool result the workspace will return.
pub const OUTPUT_LIMIT: usize = 24 * 1024;
/// Most directory entries one search will visit.
const SCAN_LIMIT: usize = 20_000;
/// Most file bytes one grep will charge before it stops.
const GREP_BYTES: usize = 16 * 1024 * 1024;
/// Most results one search will report.
const MAX_RESULTS: usize = 500;
/// Bytes inspected before a file is judged text or binary.
const TEXT_HEAD: usize = 8 * 1024;
/// Most bytes one matched grep line contributes to a result.
const LINE_LIMIT: usize = 2048;
/// Deepest directory recursion a find or grep performs.
const SEARCH_DEPTH: usize = 64;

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
pub fn safe_path(path: &Path) -> Result<()> {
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

/// Decode a PNG, JPEG, GIF or WebP image under an allocation ceiling.
pub fn decode_bounded_image(bytes: &[u8]) -> Result<image::DynamicImage> {
    ensure!(
        bytes.len() <= IMAGE_LIMIT,
        "image exceeds the 512 KiB limit"
    );
    let format = image::guess_format(bytes).context("unsupported image format")?;
    ensure!(
        matches!(
            format,
            image::ImageFormat::Png
                | image::ImageFormat::Jpeg
                | image::ImageFormat::Gif
                | image::ImageFormat::WebP
        ),
        "unsupported image format"
    );
    let mut reader = image::ImageReader::with_format(io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode()?)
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
        for _ in 0..args.limit.get().min(MAX_RESULTS) {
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

    /// List, find or grep inside the workspace, charging a byte budget to text
    /// files only and never following a link out of the tree.
    pub fn search(&self, browse: &Browse, search: Search<'_>) -> Result<SearchOutput> {
        safe_path(&browse.path)?;
        let base = if browse.path.components().all(|c| c == Component::CurDir) {
            self.root.clone()
        } else {
            // The walker resolves its start by path, which follows links; open
            // every component without following one first so a link in the
            // start path cannot list a tree outside the workspace.
            let (parent, name) = open_parent(&self.dir, &browse.path)?;
            let meta = parent.symlink_metadata(&name)?;
            ensure!(
                !meta.file_type().is_symlink(),
                "refusing to search through a link"
            );
            self.root.join(&browse.path)
        };
        let depth = match search {
            Search::List => 1,
            Search::Find(_) | Search::Grep { .. } => SEARCH_DEPTH,
        };
        let mut scanner = Scanner {
            dir: &self.dir,
            root: &self.root,
            search,
            limit: browse.limit.get().min(MAX_RESULTS),
            output_bytes: 0,
            remaining_bytes: GREP_BYTES,
            scanned_bytes: 0,
            skipped: 0,
            truncated: false,
            entries: Vec::new(),
        };
        let mut walk = ignore::WalkBuilder::new(&base);
        walk.follow_links(false)
            .max_depth(Some(depth))
            .max_filesize(Some(FILE_LIMIT as u64));
        for (visited, entry) in walk.build().enumerate() {
            if visited == SCAN_LIMIT {
                scanner.truncated = true;
                break;
            }
            let Ok(entry) = entry else {
                // An unreadable directory is reported by the walker, never fatal.
                scanner.skipped += 1;
                continue;
            };
            if !scanner.visit(&entry) {
                break;
            }
        }
        scanner.finish()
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
    NonZeroUsize::new(MAX_RESULTS).unwrap_or(NonZeroUsize::MIN)
}

fn workspace_root() -> PathBuf {
    PathBuf::from(".")
}

/// A glob matcher plus whether the pattern contained a separator.
pub type Pattern = (GlobMatcher, bool);

pub fn glob(pattern: &str) -> Result<Pattern> {
    Ok((
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()?
            .compile_matcher(),
        pattern.contains('/'),
    ))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// Path relative to the workspace, using / between components.
    pub path: PathBuf,
    #[serde(default = "first_line")]
    pub offset: NonZeroUsize,
    #[serde(default = "max_results")]
    #[schemars(range(max = MAX_RESULTS))]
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Browse {
    /// Path relative to the workspace, using / between components.
    #[serde(default = "workspace_root")]
    pub path: PathBuf,
    #[serde(default = "max_results")]
    #[schemars(range(max = MAX_RESULTS))]
    pub limit: NonZeroUsize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepArgs {
    #[serde(flatten)]
    pub browse: Browse,
    pub pattern: String,
    #[serde(default, rename = "ignoreCase")]
    pub ignore_case: bool,
    #[serde(default)]
    pub literal: bool,
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub glob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindArgs {
    #[serde(flatten)]
    pub browse: Browse,
    pub pattern: String,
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

#[derive(Debug, Serialize)]
pub struct SearchOutput {
    pub entries: Vec<SearchEntry>,
    pub truncated: bool,
    pub skipped_files: usize,
    /// Bytes charged to the grep budget; binary files cost nothing.
    pub scanned_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchEntry {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub directory: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub clipped: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Copy, Debug)]
pub enum Search<'a> {
    List,
    Find(&'a Pattern),
    Grep {
        regex: &'a regex::Regex,
        glob: Option<&'a Pattern>,
    },
}

struct Scanner<'a> {
    dir: &'a Dir,
    root: &'a Path,
    search: Search<'a>,
    limit: usize,
    entries: Vec<SearchEntry>,
    output_bytes: usize,
    remaining_bytes: usize,
    scanned_bytes: usize,
    skipped: usize,
    truncated: bool,
}

impl Scanner<'_> {
    /// Visit one walked entry, returning false once no more work is useful.
    fn visit(&mut self, entry: &ignore::DirEntry) -> bool {
        let Some(kind) = entry.file_type() else {
            return true;
        };
        if entry.depth() == 0 && kind.is_dir() {
            return true;
        }
        let Ok(path) = entry.path().strip_prefix(self.root) else {
            return true;
        };
        if safe_path(path).is_err() {
            return true;
        }
        let pattern = match self.search {
            Search::List => None,
            Search::Find(pattern) => Some(pattern),
            Search::Grep { glob, .. } => glob,
        };
        if let Some((matcher, nested)) = pattern {
            let candidate = if *nested {
                path
            } else {
                Path::new(path.file_name().unwrap_or_default())
            };
            if !matcher.is_match(candidate) {
                return true;
            }
        }
        match self.search {
            Search::List | Search::Find(_) => {
                // The walker descends by path, so a directory swapped for a
                // link after the start check could still be listed; report a
                // name only when it is reachable from the root without a link.
                if !reachable(self.dir, path) {
                    self.skipped += 1;
                    return true;
                }
                self.push(SearchEntry {
                    path: display(path),
                    line: None,
                    text: None,
                    directory: kind.is_dir(),
                    clipped: false,
                })
            }
            Search::Grep { regex, .. } => {
                if !kind.is_file() {
                    return true;
                }
                self.grep(path, regex)
            }
        }
    }

    fn grep(&mut self, path: &Path, regex: &regex::Regex) -> bool {
        let Ok(Some(bytes)) = read_grep_file(self.dir, path) else {
            // A binary, oversized or unreadable file costs no grep budget.
            self.skipped += 1;
            return true;
        };
        let Some(remaining) = self.remaining_bytes.checked_sub(bytes.len()) else {
            self.truncated = true;
            return false;
        };
        self.remaining_bytes = remaining;
        self.scanned_bytes += bytes.len();
        let Ok(text) = text(&bytes) else {
            self.skipped += 1;
            return true;
        };
        for (index, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            let clipped = &line[..line.floor_char_boundary(LINE_LIMIT)];
            let clipped_flag = clipped.len() < line.len();
            let entry = SearchEntry {
                path: display(path),
                line: Some(index + 1),
                text: Some(clipped.to_owned()),
                directory: false,
                clipped: clipped_flag,
            };
            if !self.push(entry) {
                return false;
            }
        }
        true
    }

    fn push(&mut self, entry: SearchEntry) -> bool {
        let size = entry.path.len() + entry.text.as_ref().map_or(0, String::len);
        if self.entries.len() >= self.limit || self.output_bytes + size > OUTPUT_LIMIT {
            self.truncated = true;
            return false;
        }
        self.output_bytes += size;
        self.entries.push(entry);
        true
    }

    fn finish(mut self) -> Result<SearchOutput> {
        self.entries.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.line.cmp(&right.line))
        });
        Ok(SearchOutput {
            entries: self.entries,
            truncated: self.truncated,
            skipped_files: self.skipped,
            scanned_bytes: self.scanned_bytes,
        })
    }
}

/// Whether `path` names an entry reached from the workspace root without
/// following a single link.
fn reachable(dir: &Dir, path: &Path) -> bool {
    open_parent(dir, path).is_ok_and(|(parent, name)| parent.symlink_metadata(name).is_ok())
}

/// Read a file for grep: the header decides text or binary before any byte is
/// charged to the caller's budget.
fn read_grep_file(dir: &Dir, path: &Path) -> Result<Option<Vec<u8>>> {
    let (parent, name) = open_parent(dir, path)?;
    let mut file = open_regular(&parent, Path::new(&name))?;
    let mut head = vec![0_u8; TEXT_HEAD];
    let mut filled = 0;
    while filled < head.len() {
        let read = file.read(&mut head[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    head.truncate(filled);
    if is_binary(&head) {
        return Ok(None);
    }
    let mut bytes = head;
    (&mut file)
        .take(FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FILE_LIMIT, "file exceeds the 4 MiB limit");
    Ok(Some(bytes))
}

/// A NUL byte or invalid UTF-8 in the header marks a file as binary. A
/// truncated trailing character is expected at the header boundary.
fn is_binary(head: &[u8]) -> bool {
    if head.contains(&0) {
        return true;
    }
    match std::str::from_utf8(head) {
        Ok(_) => false,
        Err(error) => error.error_len().is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> Result<(tempfile::TempDir, Workspace)> {
        let directory = tempfile::tempdir()?;
        let workspace = Workspace::open(directory.path())?;
        Ok((directory, workspace))
    }

    fn read_args(path: &str) -> ReadArgs {
        ReadArgs {
            path: PathBuf::from(path),
            offset: first_line(),
            limit: max_results(),
        }
    }

    fn write_args(path: &str, content: &str, revision: Option<&str>) -> WriteArgs {
        WriteArgs {
            path: PathBuf::from(path),
            content: content.into(),
            revision: revision.map(str::to_owned),
        }
    }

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

    #[cfg(windows)]
    #[test]
    fn windows_absolute_and_stream_paths_are_refused() {
        for path in [r"C:\Windows\win.ini", r"C:notes.txt", r"\\server\share\x"] {
            assert!(
                safe_path(Path::new(path)).is_err(),
                "{path} must be refused"
            );
        }
        // The stream separator is refused even though it is a valid file name.
        assert!(safe_path(Path::new("report.txt:hidden")).is_err());
        assert!(safe_path(Path::new("report.txt")).is_ok());
    }

    #[test]
    fn dotenv_and_git_files_are_never_read_even_when_they_exist() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::write(directory.path().join(".env"), "TOKEN=secret")?;
        std::fs::create_dir_all(directory.path().join(".git"))?;
        std::fs::write(directory.path().join(".git").join("config"), "[core]")?;
        for path in [".env", ".git/config"] {
            assert!(workspace.load(Path::new(path)).is_err(), "{path} must fail");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_workspace_are_never_followed() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::os::unix::fs::symlink("/etc/hosts", directory.path().join("outside"))?;
        assert!(workspace.load(Path::new("outside")).is_err());
        std::fs::create_dir(directory.path().join("linked"))?;
        std::os::unix::fs::symlink("/etc", directory.path().join("linked").join("etc"))?;
        assert!(workspace.load(Path::new("linked/etc/hosts")).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_symlinks_out_of_the_workspace_are_never_followed() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = directory
            .path()
            .parent()
            .context("parent")?
            .join("ene-outside");
        std::fs::write(&outside, "outside")?;
        std::os::windows::fs::symlink_file(&outside, directory.path().join("outside"))?;
        assert!(workspace.load(Path::new("outside")).is_err());
        drop(std::fs::remove_file(outside));
        Ok(())
    }

    #[test]
    fn atomic_edit_replaces_the_file_and_checks_the_revision() -> Result<()> {
        let (directory, workspace) = workspace()?;
        workspace.write(&write_args("notes.txt", "one\ntwo\n", None))?;
        let read = workspace.read(&read_args("notes.txt"))?;
        let edited = workspace.edit(&EditArgs {
            path: PathBuf::from("notes.txt"),
            edits: vec![Edit {
                old_text: "two".into(),
                new_text: "three".into(),
            }],
            revision: read.revision.clone(),
        })?;
        assert_eq!(edited.bytes, "one\nthree\n".len());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt"))?,
            "one\nthree\n"
        );
        let stale = workspace.edit(&EditArgs {
            path: PathBuf::from("notes.txt"),
            edits: vec![Edit {
                old_text: "three".into(),
                new_text: "four".into(),
            }],
            revision: read.revision,
        });
        assert_eq!(
            stale.map(|_| ()).unwrap_err().to_string(),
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
        workspace.write(&write_args("notes.txt", "a", None))?;
        assert!(
            workspace
                .write(&write_args("notes.txt", "b", None))
                .is_err()
        );
        let read = workspace.read(&read_args("notes.txt"))?;
        let ambiguous = workspace.edit(&EditArgs {
            path: PathBuf::from("notes.txt"),
            edits: vec![Edit {
                old_text: "missing".into(),
                new_text: "x".into(),
            }],
            revision: read.revision,
        });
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
                workspace
                    .write(&write_args(path, "x", None))
                    .map(|_| ())
                    .is_err(),
                "{path} must be refused"
            );
        }
        assert!(!directory.path().join(".env").exists());
        assert!(!directory.path().join(".git").exists());
        assert!(!directory.path().join("keys").exists());
        // A name the workspace writes is still written.
        workspace.write(&write_args("notes.txt", "a", None))?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("notes.txt"))?,
            "a"
        );
        Ok(())
    }

    #[test]
    fn binary_files_cost_no_grep_budget_and_keep_text_results() -> Result<()> {
        let (directory, workspace) = workspace()?;
        for index in 0..4 {
            std::fs::write(
                directory.path().join(format!("binary{index}.bin")),
                vec![0_u8; 64 * 1024],
            )?;
        }
        std::fs::write(directory.path().join("notes.txt"), "needle\nsecond\n")?;
        let browse = Browse {
            path: PathBuf::from("."),
            limit: max_results(),
        };
        let regex = regex::Regex::new("needle")?;
        let found = workspace.search(
            &browse,
            Search::Grep {
                regex: &regex,
                glob: None,
            },
        )?;
        assert_eq!(found.skipped_files, 4);
        assert_eq!(found.scanned_bytes, "needle\nsecond\n".len());
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].path, "notes.txt");
        assert_eq!(found.entries[0].line, Some(1));
        Ok(())
    }

    #[test]
    fn search_lists_and_finds_without_leaving_the_workspace() -> Result<()> {
        let (directory, workspace) = workspace()?;
        std::fs::create_dir_all(directory.path().join("src"))?;
        std::fs::write(
            directory.path().join("src").join("main.rs"),
            "fn main() {}\n",
        )?;
        let browse = Browse {
            path: PathBuf::from("."),
            limit: max_results(),
        };
        let listed = workspace.search(&browse, Search::List)?;
        assert!(
            listed
                .entries
                .iter()
                .any(|entry| entry.path == "src" && entry.directory)
        );
        let pattern = glob("**/*.rs")?;
        let found = workspace.search(&browse, Search::Find(&pattern))?;
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].path, "src/main.rs");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn a_name_behind_a_link_is_not_reachable() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("secret.txt"), "x")?;
        std::fs::create_dir_all(directory.path().join("inside"))?;
        std::fs::write(directory.path().join("inside").join("a.txt"), "a")?;
        std::os::unix::fs::symlink(outside.path(), directory.path().join("link"))?;
        assert!(reachable(&workspace.dir, Path::new("inside/a.txt")));
        assert!(!reachable(&workspace.dir, Path::new("link/secret.txt")));
        // A directory swapped for a link after the walk began is refused too.
        std::fs::remove_dir_all(directory.path().join("inside"))?;
        std::os::unix::fs::symlink(outside.path(), directory.path().join("inside"))?;
        assert!(!reachable(&workspace.dir, Path::new("inside/secret.txt")));
        Ok(())
    }

    #[test]
    fn search_refuses_a_start_path_through_a_link_out_of_the_workspace() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = tempfile::tempdir()?;
        std::fs::create_dir_all(outside.path().join("subdir"))?;
        std::fs::write(outside.path().join("subdir").join("secret.txt"), "x")?;
        std::fs::create_dir_all(directory.path().join("inside"))?;
        std::fs::write(directory.path().join("inside").join("a.txt"), "a")?;
        let link = directory.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link)?;
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(outside.path(), &link).is_err() {
            // Creating a directory symlink needs Developer Mode or elevation.
            return Ok(());
        }
        let pattern = glob("**/*")?;
        for path in ["link", "link/subdir", "./link/subdir", "inside/../link"] {
            let browse = Browse {
                path: PathBuf::from(path),
                limit: max_results(),
            };
            assert!(
                workspace.search(&browse, Search::List).is_err(),
                "ls {path} must be refused"
            );
            assert!(
                workspace.search(&browse, Search::Find(&pattern)).is_err(),
                "find {path} must be refused"
            );
        }
        let browse = Browse {
            path: PathBuf::from("inside"),
            limit: max_results(),
        };
        let listed = workspace.search(&browse, Search::List)?;
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].path, "inside/a.txt");
        // Listing the root never descends into the link either.
        let root = Browse {
            path: PathBuf::from("."),
            limit: max_results(),
        };
        let found = workspace.search(&root, Search::Find(&pattern))?;
        assert!(found.entries.iter().all(|e| !e.path.contains("secret")));
        Ok(())
    }

    #[test]
    fn a_search_that_hits_the_scan_limit_reports_truncation() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let browse = Browse {
            path: PathBuf::from("."),
            limit: max_results(),
        };
        let pattern = glob("no-match")?;
        // The walker yields the root first, so this many files fill the limit.
        for index in 1..SCAN_LIMIT {
            std::fs::write(directory.path().join(format!("f{index}")), "")?;
        }
        assert!(!workspace.search(&browse, Search::Find(&pattern))?.truncated);
        std::fs::write(directory.path().join("one-more"), "")?;
        assert!(workspace.search(&browse, Search::Find(&pattern))?.truncated);
        Ok(())
    }

    #[test]
    fn the_header_check_separates_text_from_binary() {
        assert!(!is_binary(b"plain text"));
        assert!(!is_binary("あ".as_bytes()));
        assert!(is_binary(&[0x00, 0x01]));
        assert!(is_binary(&[0xff, 0xfe, 0xfd]));
        // A character cut by the header boundary is not binary.
        assert!(!is_binary(&"あい".as_bytes()[..4]));
    }

    #[test]
    fn bounded_image_decoding_rejects_other_formats() -> Result<()> {
        let directory = tempfile::tempdir()?;
        image::RgbImage::new(2, 3).save(directory.path().join("tiny.png"))?;
        let bytes = std::fs::read(directory.path().join("tiny.png"))?;
        let decoded = decode_bounded_image(&bytes)?;
        assert_eq!((decoded.width(), decoded.height()), (2, 3));
        assert!(decode_bounded_image(b"not an image").is_err());
        Ok(())
    }

    #[test]
    fn read_paginates_when_multiple_lines_exceed_output_limit() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let line = format!("{}\n", "a".repeat(OUTPUT_LIMIT / 2 + 16));
        std::fs::write(directory.path().join("long.txt"), format!("{line}{line}"))?;
        let first = workspace.read(&ReadArgs {
            path: PathBuf::from("long.txt"),
            offset: NonZeroUsize::MIN,
            limit: max_results(),
        })?;
        assert_eq!(first.text, line);
        assert_eq!(first.next_offset, Some(2));
        let second = workspace.read(&ReadArgs {
            path: PathBuf::from("long.txt"),
            offset: NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN),
            limit: max_results(),
        })?;
        assert_eq!(second.text, line);
        assert_eq!(second.next_offset, None);
        Ok(())
    }
}
