//! Listing, finding and searching the files of a workspace, within a budget.

use crate::{
    FILE_LIMIT, MAX_RESULTS, OUTPUT_LIMIT, Workspace, display, max_results, open_parent,
    open_regular, safe_path, text,
};
use anyhow::{Result, ensure};
use cap_std::fs::Dir;
use globset::{GlobBuilder, GlobMatcher};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    io::Read as _,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
};

/// Most directory entries one search will visit.
const SCAN_LIMIT: usize = 20_000;
/// Most file bytes one grep will charge before it stops.
const GREP_BYTES: usize = 16 * 1024 * 1024;
/// Bytes inspected before a file is judged text or binary.
const TEXT_HEAD: u64 = 8 * 1024;
/// Most bytes one matched grep line contributes to a result.
const LINE_LIMIT: usize = 2048;
/// Deepest directory recursion a find or grep performs.
const SEARCH_DEPTH: usize = 64;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Browse {
    /// Path relative to the workspace, using / between components.
    #[serde(default = "workspace_root")]
    pub path: PathBuf,
    #[serde(default = "max_results")]
    #[schemars(range(max = MAX_RESULTS.get()))]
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

fn workspace_root() -> PathBuf {
    PathBuf::from(".")
}

/// A glob over workspace paths. One without a separator matches file names in
/// any folder.
#[derive(Debug)]
pub struct Pattern {
    matcher: GlobMatcher,
    whole_path: bool,
}

impl Pattern {
    pub fn new(glob: &str) -> Result<Self> {
        Ok(Self {
            matcher: GlobBuilder::new(glob)
                .literal_separator(true)
                .build()?
                .compile_matcher(),
            whole_path: glob.contains('/'),
        })
    }

    fn matches(&self, path: &Path) -> bool {
        if self.whole_path {
            self.matcher.is_match(path)
        } else {
            path.file_name()
                .is_some_and(|name| self.matcher.is_match(name))
        }
    }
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

impl Workspace {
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
            limit: browse.limit.min(MAX_RESULTS).get(),
            output_bytes: 0,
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
        Ok(scanner.finish())
    }
}

struct Scanner<'a> {
    dir: &'a Dir,
    root: &'a Path,
    search: Search<'a>,
    limit: usize,
    entries: Vec<SearchEntry>,
    output_bytes: usize,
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
        if pattern.is_some_and(|pattern| !pattern.matches(path)) {
            return true;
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
        let Ok(text) = read_text(self.dir, path) else {
            // A binary, oversized or unreadable file costs no grep budget.
            self.skipped += 1;
            return true;
        };
        if self.scanned_bytes + text.len() > GREP_BYTES {
            self.truncated = true;
            return false;
        }
        self.scanned_bytes += text.len();
        for (index, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            let text = &line[..line.floor_char_boundary(LINE_LIMIT)];
            let entry = SearchEntry {
                path: display(path),
                line: Some(index + 1),
                text: Some(text.to_owned()),
                directory: false,
                clipped: text.len() < line.len(),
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

    fn finish(mut self) -> SearchOutput {
        self.entries.sort_by(|left, right| {
            left.path
                .cmp(&right.path)
                .then_with(|| left.line.cmp(&right.line))
        });
        SearchOutput {
            entries: self.entries,
            truncated: self.truncated,
            skipped_files: self.skipped,
            scanned_bytes: self.scanned_bytes,
        }
    }
}

/// Whether `path` names an entry reached from the workspace root without
/// following a single link.
fn reachable(dir: &Dir, path: &Path) -> bool {
    open_parent(dir, path).is_ok_and(|(parent, name)| parent.symlink_metadata(name).is_ok())
}

/// Reads a file to search. One that is binary shows it in its head, so nothing
/// more of it is read.
fn read_text(dir: &Dir, path: &Path) -> Result<String> {
    let (parent, name) = open_parent(dir, path)?;
    let mut file = open_regular(&parent, Path::new(&name))?;
    let mut bytes = Vec::new();
    (&mut file).take(TEXT_HEAD).read_to_end(&mut bytes)?;
    ensure!(!bytes.contains(&0), "file is binary");
    file.take(FILE_LIMIT as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FILE_LIMIT, "file exceeds the 4 MiB limit");
    Ok(text(&bytes)?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{browse, link, put_file, workspace};

    #[test]
    fn binary_files_cost_no_grep_budget_and_keep_text_results() -> Result<()> {
        let (directory, workspace) = workspace()?;
        for index in 0..4 {
            put_file(
                &directory,
                &format!("binary{index}.bin"),
                vec![0_u8; 64 * 1024],
            )?;
        }
        put_file(&directory, "notes.txt", "needle\nsecond\n")?;
        let regex = regex::Regex::new("needle")?;
        let found = workspace.search(
            &browse("."),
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
        put_file(&directory, "src/main.rs", "fn main() {}\n")?;
        let listed = workspace.search(&browse("."), Search::List)?;
        assert!(
            listed
                .entries
                .iter()
                .any(|entry| entry.path == "src" && entry.directory)
        );
        let pattern = Pattern::new("**/*.rs")?;
        let found = workspace.search(&browse("."), Search::Find(&pattern))?;
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].path, "src/main.rs");
        Ok(())
    }

    /// A name behind a link is not reachable, and neither is a folder swapped
    /// for a link after the walk began.
    #[test]
    fn a_name_behind_a_link_is_not_reachable() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = tempfile::tempdir()?;
        put_file(&outside, "secret.txt", "x")?;
        put_file(&directory, "inside/a.txt", "a")?;
        link(&directory, outside.path(), "link")?;
        assert!(reachable(&workspace.dir, Path::new("inside/a.txt")));
        assert!(!reachable(&workspace.dir, Path::new("link/secret.txt")));
        // A directory swapped for a link after the walk began is refused too.
        std::fs::remove_dir_all(directory.path().join("inside"))?;
        link(&directory, outside.path(), "inside")?;
        assert!(!reachable(&workspace.dir, Path::new("inside/secret.txt")));
        Ok(())
    }

    #[test]
    fn search_refuses_a_start_path_through_a_link_out_of_the_workspace() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let outside = tempfile::tempdir()?;
        put_file(&outside, "subdir/secret.txt", "x")?;
        put_file(&directory, "inside/a.txt", "a")?;
        link(&directory, outside.path(), "link")?;
        let pattern = Pattern::new("**/*")?;
        for path in ["link", "link/subdir", "./link/subdir", "inside/../link"] {
            let browse = browse(path);
            assert!(
                workspace.search(&browse, Search::List).is_err(),
                "ls {path} must be refused"
            );
            assert!(
                workspace.search(&browse, Search::Find(&pattern)).is_err(),
                "find {path} must be refused"
            );
        }
        let listed = workspace.search(&browse("inside"), Search::List)?;
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].path, "inside/a.txt");
        // Listing the root never descends into the link either.
        let found = workspace.search(&browse("."), Search::Find(&pattern))?;
        assert!(found.entries.iter().all(|e| !e.path.contains("secret")));
        Ok(())
    }

    #[test]
    fn a_search_that_hits_the_scan_limit_reports_truncation() -> Result<()> {
        let (directory, workspace) = workspace()?;
        let pattern = Pattern::new("no-match")?;
        // The walker yields the root first, so this many files fill the limit.
        for index in 1..SCAN_LIMIT {
            put_file(&directory, &format!("f{index}"), "")?;
        }
        assert!(
            !workspace
                .search(&browse("."), Search::Find(&pattern))?
                .truncated
        );
        put_file(&directory, "one-more", "")?;
        assert!(
            workspace
                .search(&browse("."), Search::Find(&pattern))?
                .truncated
        );
        Ok(())
    }
}
