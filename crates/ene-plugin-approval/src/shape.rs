//! What one call looks like to a rule, and how much harm it can do.
//!
//! A [`Shape`] is one `FrozenCall` read once: the tool, the command line and
//! the segments a shell would run, the paths, the app, the MCP server, and the
//! screen control the call presses. On top of that sits the judgement the rest
//! of the plugin shares: the risk the call is held to, whether it is escalated
//! and whether it hides what it runs
//! ([work](docs/design/work.md) 3-2, [the risk tiers](docs/design/work.md#危険度の区分)).
//!
//! Two rules keep this honest:
//!
//! - The arguments may raise a call to `external`, never lower it, so a tool
//!   that declares itself a read is still screened when it sends something.
//! - A tool that declares nothing is never a read because of its name; its
//!   name may only say it reaches outside.

use ene_domain::safety::FrozenCall;
use ene_domain::types::{Risk, ToolDef};
use serde_json::Value;

use crate::actions;
use crate::shell::{Program, Scanned, holds_a_variable, is_opaque, program, scan};

/// The argument names a command may arrive under.
const COMMAND_KEYS: [&str; 5] = ["command", "cmd", "script", "shell", "line"];

/// The argument names a working directory may arrive under.
const CWD_KEYS: [&str; 4] = ["cwd", "workdir", "working_directory", "workdir_path"];

/// The words that make an argument name a path, read one word at a time so
/// `new_path`, `filePath` and `target_folder` all name one.
const PATH_WORDS: [&str; 14] = [
    "path",
    "paths",
    "file",
    "files",
    "filename",
    "dir",
    "directory",
    "folder",
    "destination",
    "dest",
    "source",
    "src",
    "target",
    "output",
];

/// The argument names whose value is a path only when it looks like one.
const SIDE_KEYS: [&str; 2] = ["from", "to"];

/// The argument names a screen operation's application may arrive under.
const APP_KEYS: [&str; 5] = ["app", "application", "app_name", "window", "program"];

/// The argument names an MCP server may arrive under.
const SERVER_KEYS: [&str; 3] = ["server", "mcp_server", "server_name"];

/// The argument names that make a file operation delete a folder.
const FOLDER_KEYS: [&str; 3] = ["dir", "directory", "folder"];

/// The argument names that ask a file operation to recurse.
const RECURSE_KEYS: [&str; 3] = ["recursive", "recurse", "recursively"];

/// The programs that change the directory the rest of a line runs in.
const DIRECTORY_PROGRAMS: [&str; 4] = ["cd", "pushd", "set-location", "chdir"];

/// The words a screen operation's tool is named with. `steps` covers the
/// scripted computer-use tools (`run_steps`), whose arguments carry the presses
/// and the typing that submit a form.
const UI_WORDS: [&str; 12] = [
    "computer", "click", "mouse", "keyboard", "screen", "window", "element", "button", "steps",
    "press", "key", "type",
];

/// The words a control is labelled with when pressing it sends, posts, buys or
/// pays.
const UI_PRESS_WORDS: [&str; 9] = [
    "submit", "send", "post", "pay", "purchase", "buy", "checkout", "publish", "order",
];

/// The Japanese labels of the same controls, matched inside a label because a
/// Japanese sentence has no word boundaries.
const UI_PRESS_LABELS: [&str; 6] = ["送信", "投稿", "購入", "支払", "注文を確定", "公開"];

/// The words that make a tool reach outside the machine or destroy for good.
const REACHING_WORDS: [&str; 10] = [
    "send", "publish", "upload", "post", "pay", "purchase", "delete", "remove", "trash", "transfer",
];

/// The words that make a tool delete something.
const DELETE_WORDS: [&str; 8] = [
    "delete", "remove", "rmdir", "unlink", "trash", "purge", "wipe", "erase",
];

/// Why one call is never let through on an allowed scope alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Escalation {
    /// A command sends something outside the machine.
    pub(crate) sends: bool,
    /// A command or a file tool deletes more than one file.
    pub(crate) deletes: bool,
    /// A screen operation presses a control that sends, posts, buys or pays.
    pub(crate) presses: bool,
    /// The risk this one call is held to is `external`.
    pub(crate) external: bool,
    /// Nobody asked for this work, and it is not a read.
    pub(crate) proactive: bool,
}

impl Escalation {
    /// Whether any reason sends this call past the fast path.
    pub(crate) fn any(&self) -> bool {
        self.sends || self.deletes || self.presses || self.external
    }

    /// Whether only the person may settle this call when nothing else answers:
    /// it reaches outside, cannot be undone, or nobody asked for it, so the
    /// conversation is no ground for the companion to agree
    /// ([work](docs/design/work.md) item 4).
    pub(crate) fn must_ask_user(&self) -> bool {
        self.any() || self.proactive
    }
}

/// One call, read once into the facts every stage judges it by.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    /// The model-facing tool name.
    pub(crate) tool: String,
    /// The command line the call runs, empty when it runs none.
    pub(crate) command: String,
    /// The command line, as a shell would read it.
    pub(crate) parsed: Scanned,
    /// The working directory the command runs in, when it is known.
    pub(crate) cwd: String,
    /// The working directory is a POSIX one, where a backslash escapes instead
    /// of separating a path.
    posix: bool,
    /// Every path the call names.
    pub(crate) paths: Vec<String>,
    /// A path argument names a folder rather than a file.
    folder_path: bool,
    /// The application a screen operation drives.
    pub(crate) app: String,
    /// The MCP server the call reaches, from the tool name or an argument.
    pub(crate) server: String,
    /// The arguments as they were frozen, for the prompt and the labels.
    pub(crate) arguments: Value,
    /// The tool runs a command line, even one this call does not spell out.
    pub(crate) runs_commands: bool,
    /// The tool drives a screen.
    pub(crate) ui: bool,
    /// The control the call presses, when that press sends, posts, buys or
    /// pays.
    pub(crate) press: Option<String>,
    /// The tool's own name deletes something.
    delete_words: bool,
}

impl Shape {
    /// Reads one frozen call, with the definition its source declared and the
    /// work folders of its session, whose first one is where a call that names no
    /// working directory runs.
    pub(crate) fn of(call: &FrozenCall, tool: Option<&ToolDef>, folders: &[String]) -> Self {
        let arguments = call.arguments();
        let tool_name = call.tool_name().to_owned();
        let command = first_string(arguments, &COMMAND_KEYS).unwrap_or_default();
        let mut paths = Vec::new();
        let mut folder_path = false;
        collect_paths(arguments, false, &mut paths, &mut folder_path);
        let server = server_of(&tool_name)
            .or_else(|| first_string(arguments, &SERVER_KEYS))
            .unwrap_or_default();
        let ui = words_of(&tool_name)
            .iter()
            .any(|word| UI_WORDS.contains(&word.as_str()));
        let press = if ui { pressed_label(arguments) } else { None };
        let runs_commands = !command.trim().is_empty() || tool.is_some_and(|tool| tool.command);
        let cwd = first_string(arguments, &CWD_KEYS)
            .or_else(|| folders.first().cloned())
            .unwrap_or_default();
        // A relative path is read from there; one with a `:` may name a drive.
        for path in &mut paths {
            if !cwd.is_empty() && !is_absolute(path) && !path.contains(':') {
                *path = format!("{cwd}/{path}");
            }
        }
        Self {
            parsed: scan(&command),
            posix: cwd.starts_with('/'),
            cwd,
            command,
            paths,
            folder_path,
            app: first_string(arguments, &APP_KEYS).unwrap_or_default(),
            server,
            arguments: arguments.clone(),
            runs_commands,
            ui,
            press,
            delete_words: words_of(&tool_name)
                .iter()
                .any(|word| DELETE_WORDS.contains(&word.as_str())),
            tool: tool_name,
        }
    }

    /// Whether the call hides the code it runs, so no rule or scope may read
    /// it.
    pub(crate) fn opaque(&self) -> bool {
        self.runs_commands
            && (self.command.trim().is_empty() || is_opaque(&self.command, self.posix))
    }

    /// Whether the command sends something outside the machine.
    pub(crate) fn sends(&self) -> bool {
        self.runs_commands && !self.opaque() && actions::sends(&self.command)
    }

    /// Whether the call deletes more than one file.
    pub(crate) fn deletes(&self) -> bool {
        if self.runs_commands {
            return !self.opaque() && actions::deletes(&self.command);
        }
        self.deletes_a_folder()
    }

    /// Whether a file operation deletes a whole folder: a deleting tool with a
    /// recursive flag, or one pointed at a folder rather than a file.
    pub(crate) fn deletes_a_folder(&self) -> bool {
        if !self.delete_words || self.paths.is_empty() {
            return false;
        }
        self.folder_path || self.recursive() || self.paths.iter().any(|path| ends_with_folder(path))
    }

    /// Whether a file operation asks to recurse into what it deletes.
    fn recursive(&self) -> bool {
        recurses(&self.arguments)
    }

    /// The risk this one call is held to: `base`, raised to `external` by what
    /// the arguments do.
    pub(crate) fn risk(&self, base: Risk) -> Risk {
        if self.sends() || self.deletes() || self.press.is_some() {
            Risk::External
        } else {
            base
        }
    }

    /// What the tool declares, before anything classifies it.
    ///
    /// An MCP tool that carries no annotation has said nothing about itself, so
    /// its own name may raise it: `send_email` is a send even when no model
    /// could classify it.
    pub(crate) fn declared_risk(&self, tool: Option<&ToolDef>) -> Risk {
        let silent = tool.is_none() || (self.names_its_server() && !tool.is_some_and(annotated));
        if silent && names_a_reach(&self.tool) {
            return Risk::External;
        }
        tool.map_or(Risk::Mutating, ToolDef::effective_risk)
    }

    /// Whether the call is a file operation on paths the call names.
    pub(crate) fn file_operation(&self) -> bool {
        !self.runs_commands && !self.ui && !self.paths.is_empty()
    }

    /// Whether every path the call names sits in one of the work folders.
    pub(crate) fn paths_inside(&self, folders: &[String]) -> bool {
        !self.paths.is_empty()
            && self
                .paths
                .iter()
                .all(|path| folders.iter().any(|folder| path_under(path, folder)))
    }

    /// Whether the command runs inside a work folder: its working directory and
    /// every path beside the command are in one, no word names a place outside
    /// them and none climbs out.
    ///
    /// Every word is read one piece at a time, so a path behind `=`, behind a
    /// `:` or carried by a short flag (`-C/etc`) is seen too, and a word holding
    /// a variable is never read as if its expansion stayed inside.
    pub(crate) fn runs_inside(&self, folders: &[String]) -> bool {
        if folders.is_empty() || !self.runs_commands || self.command.trim().is_empty() {
            return false;
        }
        let mut places = std::iter::once(&self.cwd).chain(&self.paths);
        if !places.all(|place| folders.iter().any(|folder| path_under(place, folder))) {
            return false;
        }
        self.parsed.segments.iter().all(|segment| {
            words_stay_inside(segment, folders) && changes_directory_readably(segment)
        })
    }

    /// Whether the call only reports state, so it passes anywhere.
    pub(crate) fn reads_status(&self) -> bool {
        self.runs_commands
            && !self.command.trim().is_empty()
            && actions::reads_status(&self.command)
    }

    /// The program of a single plain command.
    pub(crate) fn program(&self) -> Option<Program> {
        if self.opaque() {
            return None;
        }
        program(self.parsed.alone()?)
    }

    /// The name of the one operation the command performs, when it has one.
    pub(crate) fn operation(&self) -> Option<String> {
        actions::granted_name(&self.command)
    }

    /// The one thing a lasting grant on this call would name: the operation the
    /// command performs, or the tool of the server the call reaches.
    ///
    /// Nothing is named for a chained or hidden command, which has no one
    /// operation to point at, so no lasting grant may cover it.
    pub(crate) fn named_operation(&self) -> Option<(crate::grants::GrantKind, String)> {
        use crate::grants::GrantKind;
        if self.runs_commands {
            return self
                .operation()
                .map(|operation| (GrantKind::Command, operation));
        }
        let operand = self.operand();
        (!operand.is_empty()).then_some((GrantKind::Tool, operand))
    }

    /// The one thing a grant on this call would name: the server's tool, or the
    /// tool itself.
    pub(crate) fn operand(&self) -> String {
        match server_of(&self.tool) {
            Some(server) => format!("{server}/{}", bare_tool(&server, &self.tool)),
            None => self.tool.clone(),
        }
    }

    /// Whether the tool name itself carries the server it reaches.
    pub(crate) fn names_its_server(&self) -> bool {
        !self.server.is_empty() && server_of(&self.tool).is_some_and(|server| server == self.server)
    }

    /// What a rule's `pattern` reads: the command, the app or the MCP server,
    /// and a path only when the call names none of those.
    pub(crate) fn pattern_target(&self) -> &str {
        [
            self.command.as_str(),
            self.app.as_str(),
            self.server.as_str(),
        ]
        .into_iter()
        .find(|name| !name.trim().is_empty())
        .unwrap_or_else(|| self.paths.first().map_or("", String::as_str))
    }

    /// The broadest scope an answer on this call can allow at once, most
    /// specific first: the command program, the folder, the app, then the
    /// server.
    ///
    /// A command line that chains commands, or that hides what it runs, has no
    /// honest program to offer: allowing `git` must never stand for
    /// `git status && git push`, and nothing may be granted around `bash -c`.
    pub(crate) fn broadest(&self) -> Option<(crate::grants::GrantKind, String)> {
        use crate::grants::GrantKind;
        let folder = self
            .paths
            .iter()
            .filter_map(|path| folder_of(path))
            .find(|folder| !is_fs_root(folder));
        let candidates = [
            (
                GrantKind::Command,
                (!self.parsed.chained)
                    .then(|| self.program())
                    .flatten()
                    .map(|program| program.name),
            ),
            (GrantKind::Dir, folder),
            (GrantKind::App, Some(self.app.trim().to_owned())),
            (
                GrantKind::Server,
                self.names_its_server()
                    .then(|| self.server.trim().to_owned()),
            ),
        ];
        candidates
            .into_iter()
            .find_map(|(kind, value)| value.filter(|value| !value.is_empty()).map(|v| (kind, v)))
    }
}

/// Whether a tool declares itself through the MCP annotations, which then say
/// what it does whether or not it was ever classified.
pub(crate) fn annotated(tool: &ToolDef) -> bool {
    tool.annotations.is_some_and(|annotations| {
        annotations.read_only_hint.is_some()
            || annotations.destructive_hint.is_some()
            || annotations.open_world_hint.is_some()
    })
}

/// Whether a tool name says the call reaches outside the machine.
fn names_a_reach(tool: &str) -> bool {
    words_of(tool)
        .iter()
        .any(|word| REACHING_WORDS.contains(&word.as_str()))
}

/// The words a name is made of, split on separators and on a change of case.
///
/// Only a lower-to-upper boundary splits, and the last capital of a run before a
/// lowercase letter, so `readFile` is `read` and `file`, `HTTPServer` is `http`
/// and `server`, and `SEND`, `PAY NOW` and `DELETE_FILE` are still the words
/// they spell.
pub(crate) fn words_of(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    for chunk in name.split(|character: char| !character.is_alphanumeric()) {
        if !chunk.is_empty() {
            words.extend(split_case(chunk));
        }
    }
    words
}

/// The words one run of letters and digits holds, each lowercased.
fn split_case(chunk: &str) -> Vec<String> {
    let letters: Vec<char> = chunk.chars().collect();
    let whole = |slice: &[char]| slice.iter().collect::<String>().to_lowercase();
    let mut words = Vec::new();
    let mut start = 0;
    for at in 1..letters.len() {
        let (previous, character) = (letters[at - 1], letters[at]);
        let boundary = (previous.is_lowercase() && character.is_uppercase())
            || (previous.is_uppercase()
                && character.is_uppercase()
                && letters.get(at + 1).is_some_and(|next| next.is_lowercase()));
        if boundary {
            words.push(whole(&letters[start..at]));
            start = at;
        }
    }
    words.push(whole(&letters[start..]));
    words
}

/// The control label a screen operation presses, when that label sends, posts,
/// buys or pays.
///
/// English labels are read word by word, so `postpone`, `sender_list` and
/// `display` are no sends; the Japanese labels are looked for inside the label,
/// because a Japanese sentence has no word boundaries.
fn pressed_label(arguments: &Value) -> Option<String> {
    let mut pressed = None;
    let mut texts = Vec::new();
    collect_strings(arguments, &mut texts);
    for text in texts {
        let english = words_of(&text)
            .iter()
            .any(|word| UI_PRESS_WORDS.contains(&word.as_str()));
        let japanese = UI_PRESS_LABELS.iter().any(|label| text.contains(label));
        if (english || japanese) && pressed.is_none() {
            pressed = Some(text);
        }
    }
    pressed
}

/// Every string a value holds, however it is nested.
fn collect_strings(value: &Value, texts: &mut Vec<String>) {
    match value {
        Value::String(text) => texts.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_strings(item, texts);
            }
        }
        Value::Object(members) => {
            for item in members.values() {
                collect_strings(item, texts);
            }
        }
        _ => {}
    }
}

/// Whether a value asks a file operation to recurse, by a flag of its own or by
/// a `-Recurse`-looking word.
fn recurses(value: &Value) -> bool {
    match value {
        Value::String(text) => text.to_lowercase().contains("recurse"),
        Value::Array(items) => items.iter().any(recurses),
        Value::Object(members) => members.iter().any(|(key, item)| {
            (RECURSE_KEYS.contains(&key.to_lowercase().as_str()) && item.as_bool().unwrap_or(false))
                || recurses(item)
        }),
        _ => false,
    }
}

/// Every path a value names under a path argument name, however it is nested.
///
/// An argument name names a path when one of its own words says so, so a
/// `new_path` or a `dest` is read too: every path a call names has to be inside
/// the work folder, not only the one the tool calls its main argument.
fn collect_paths(value: &Value, named: bool, paths: &mut Vec<String>, folder: &mut bool) {
    match value {
        Value::String(text) if named && !text.trim().is_empty() => paths.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                collect_paths(item, named, paths, folder);
            }
        }
        Value::Object(members) => {
            for (key, item) in members {
                let words = words_of(key);
                if words
                    .iter()
                    .any(|word| FOLDER_KEYS.contains(&word.as_str()))
                {
                    *folder = true;
                }
                collect_paths(item, named || names_a_path(&words, item), paths, folder);
            }
        }
        _ => {}
    }
}

/// Whether an argument name names a path: one of its words says so, or it is a
/// `from`/`to` side whose value looks like a path.
fn names_a_path(words: &[String], value: &Value) -> bool {
    words.iter().any(|word| PATH_WORDS.contains(&word.as_str()))
        || (words.iter().any(|word| SIDE_KEYS.contains(&word.as_str())) && looks_like_a_path(value))
}

/// Whether a value is spelled like a path rather than like a name.
fn looks_like_a_path(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            text.contains('/')
                || text.contains('\\')
                || text.starts_with('~')
                || text.starts_with('.')
        }
        Value::Array(items) => items.iter().any(looks_like_a_path),
        _ => false,
    }
}

/// The first value of the first argument name present.
fn first_string(arguments: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
}

/// Whether a path names a folder by its trailing separator.
fn ends_with_folder(path: &str) -> bool {
    path.ends_with('/') || path.ends_with('\\')
}

/// Whether every word of one segment names only places inside a work folder.
///
/// A word holding a variable, a word climbing out with `..`, and an absolute
/// path outside the folders all disqualify the segment, wherever that path sits
/// inside the word.
fn words_stay_inside(words: &[String], folders: &[String]) -> bool {
    words.iter().all(|word| {
        !word.contains("..")
            && pieces_of(word).into_iter().all(|piece| {
                // A variable expands to a place nobody here can see, and an
                // absolute path outside the folders leaves them.
                !holds_a_variable(piece)
                    && (!is_absolute(piece)
                        || folders.iter().any(|folder| path_under(piece, folder)))
            })
    })
}

/// The places one word names: the word itself, the value after an `=` or a `:`,
/// and what a short flag carries (`-C/etc`). The `:` of a URL scheme carries no
/// path, so it does not split.
fn pieces_of(word: &str) -> Vec<&str> {
    let mut pieces = vec![word];
    for (at, character) in word.char_indices() {
        let after = word.get(at + 1..).unwrap_or_default();
        if character == '=' || (character == ':' && !after.starts_with("//")) {
            pieces.push(after);
        }
    }
    if let Some(rest) = word.strip_prefix('-') {
        let tail = rest.trim_start_matches(|character: char| character.is_ascii_alphabetic());
        if tail.len() < rest.len() {
            pieces.push(tail);
        }
    }
    pieces
}

/// Whether the segment's `cd` has a target this module can read, so the commands
/// after it run where it leaves them. A `cd` with no target, with `-` or with a
/// variable changes the directory somewhere unknown.
fn changes_directory_readably(words: &[String]) -> bool {
    let Some(program) = program(words) else {
        return true;
    };
    if !DIRECTORY_PROGRAMS.contains(&program.name.as_str()) {
        return true;
    }
    program
        .args
        .iter()
        .find(|word| !word.starts_with('-'))
        .is_some_and(|target| {
            !target.is_empty()
                && target != "-"
                && !target.contains("..")
                && !holds_a_variable(target)
        })
}

/// Whether a word names an absolute path outside any folder, or the home
/// folder a `~` stands for.
fn is_absolute(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with('~')
        || word.starts_with('\\')
        || word
            .char_indices()
            .nth(1)
            .is_some_and(|(_, second)| second == ':')
}

/// The MCP server a `mcp_<server>__<tool>` tool name reaches.
pub(crate) fn server_of(tool: &str) -> Option<String> {
    let rest = tool.strip_prefix("mcp_")?;
    let (server, _) = rest.split_once("__")?;
    (!server.is_empty()).then(|| server.to_owned())
}

/// The name a tool has inside its server: `mcp_github__create_issue` is
/// `create_issue` on `github`.
pub(crate) fn bare_tool<'a>(server: &str, tool: &'a str) -> &'a str {
    let prefix = format!("mcp_{server}__");
    tool.strip_prefix(prefix.as_str()).unwrap_or(tool)
}

/// The folder a path sits in, when that is a folder at all: a file at a
/// filesystem root has the root as its parent, and "everything in `/`" is never
/// offered nor recorded.
fn folder_of(path: &str) -> Option<String> {
    let normalized = normalize_path(path)?;
    let at = normalized.rfind('/')?;
    let folder = match at {
        0 => "/".to_owned(),
        at => normalized.get(..at)?.to_owned(),
    };
    Some(folder)
}

/// A path in one lexical form: `\` written as `/`, no `.` segment, no `//`,
/// and every `..` folded into the segment above it.
///
/// `None` means the path cannot be read honestly: it is empty, or a `..` would
/// climb above the root, which is what a traversal attempt looks like.
pub(crate) fn normalize_path(path: &str) -> Option<String> {
    let unified = path.trim().replace('\\', "/");
    if unified.is_empty() {
        return None;
    }
    let (prefix, rest) = split_prefix(&unified);
    let absolute = !prefix.is_empty() || unified.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                // A `..` that would climb above the root is no path at all.
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    let joined = segments.join("/");
    if !absolute {
        return Some(joined);
    }
    if prefix.is_empty() {
        return Some(format!("/{joined}"));
    }
    Some(if joined.is_empty() {
        prefix
    } else {
        format!("{prefix}/{joined}")
    })
}

/// The drive prefix of a Windows path (`c:`) and what follows it, or no prefix
/// and the whole path.
fn split_prefix(path: &str) -> (String, &str) {
    let mut characters = path.chars();
    if let (Some(letter), Some(':')) = (characters.next(), characters.next())
        && letter.is_ascii_alphabetic()
    {
        return (
            format!("{}:", letter.to_ascii_lowercase()),
            path.get(2..).unwrap_or_default(),
        );
    }
    (String::new(), path)
}

/// Whether a normalized path is a filesystem root (`/` or `c:`).
pub(crate) fn is_fs_root(normalized: &str) -> bool {
    normalized == "/" || (normalized.len() == 2 && normalized.ends_with(':'))
}

/// Whether `path` sits in `dir` or below it, however the separators and the
/// case were written.
///
/// Both sides are normalized first, so `..` never climbs out of the folder it
/// names: `/home/u/ene/../.ssh/id_rsa` is not below `/home/u/ene`. A
/// filesystem root is never a folder one sits under.
pub(crate) fn path_under(path: &str, dir: &str) -> bool {
    let Some(path) = normalize_path(path) else {
        return false;
    };
    let Some(dir) = normalize_path(dir) else {
        return false;
    };
    if is_fs_root(&dir) {
        return false;
    }
    let path = path.to_lowercase();
    let dir = dir.to_lowercase();
    path == dir || path.starts_with(&format!("{dir}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_scope_covers_what_sits_below_it() {
        assert!(path_under("/home/u/ene/a.txt", "/home/u/ene"));
        assert!(path_under("/home/u/ene/deep/a.txt", "/home/u/ene/"));
        assert!(path_under("C:\\Users\\u\\ene\\a.txt", "c:\\users\\u\\ene"));
        assert!(!path_under("/home/u/elsewhere/a.txt", "/home/u/ene"));
        assert!(
            !path_under("/home/u/energy/a.txt", "/home/u/ene"),
            "a shared prefix is not a folder"
        );
        assert!(!path_under("/etc/passwd", "/"), "a root is never a folder");
    }

    #[test]
    fn a_traversal_never_lands_inside_a_folder() {
        assert!(!path_under("/home/u/ene/../.ssh/id_rsa", "/home/u/ene"));
        assert!(!path_under(r"C:\ene\..\..\Users\u\.ssh\id_rsa", r"C:\ene"));
        assert!(path_under("/home/u/ene/deep/../a.txt", "/home/u/ene"));
        assert_eq!(normalize_path("/../etc"), None, "nothing sits above a root");
        assert_eq!(normalize_path("../etc"), None);
    }

    #[test]
    fn a_path_is_read_in_one_lexical_form() {
        assert_eq!(
            normalize_path("/home/u/ene/./deep//a.txt").as_deref(),
            Some("/home/u/ene/deep/a.txt")
        );
        assert_eq!(
            normalize_path(r"C:\ene\a.txt").as_deref(),
            Some("c:/ene/a.txt")
        );
        assert_eq!(
            folder_of("/home/u/ene/a.txt").as_deref(),
            Some("/home/u/ene")
        );
        assert_eq!(folder_of("/a.txt").as_deref(), Some("/"));
        assert!(is_fs_root("/"));
        assert!(is_fs_root("c:"));
    }

    #[test]
    fn words_split_separators_and_camel_case() {
        assert_eq!(words_of("workspace.read"), vec!["workspace", "read"]);
        assert_eq!(
            words_of("mcp_github__list_issues"),
            vec!["mcp", "github", "list", "issues"]
        );
        assert_eq!(words_of("readFile"), vec!["read", "file"]);
        assert_eq!(words_of("注文を確定"), vec!["注文を確定"], "one word");
    }

    #[test]
    fn a_label_is_read_word_by_word() {
        for label in ["Send", "send-button", "Pay now", "Checkout"] {
            assert!(
                pressed_label(&serde_json::json!({ "label": label })).is_some(),
                "{label}"
            );
        }
        for label in ["postpone", "sender_list", "display", "Inbox"] {
            assert!(
                pressed_label(&serde_json::json!({ "label": label })).is_none(),
                "{label} is no send"
            );
        }
        for label in [
            "送信する",
            "投稿",
            "購入します",
            "支払",
            "注文を確定",
            "公開する",
        ] {
            assert!(
                pressed_label(&serde_json::json!({ "label": label })).is_some(),
                "{label}"
            );
        }
        assert!(pressed_label(&serde_json::json!({})).is_none());
    }

    #[test]
    fn a_name_that_reaches_outside_says_so() {
        assert!(names_a_reach("mcp_github__send_message"));
        assert!(names_a_reach("workspace.delete"));
        assert!(!names_a_reach("workspace.read"));
        assert!(!names_a_reach("postpone_sender_list"));
    }
}
