//! What one call looks like to a rule, and how much harm it can do.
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

use super::actions;
use super::shell::{Program, Scanned, holds_a_variable, is_opaque, program, scan};
use crate::policy::grants::GrantKind;

/// The argument names a command may arrive under.
const COMMAND_KEYS: [&str; 5] = ["command", "cmd", "script", "shell", "line"];

const CWD_KEYS: [&str; 4] = ["cwd", "workdir", "working_directory", "workdir_path"];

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

const SIDE_KEYS: [&str; 2] = ["from", "to"];

const APP_KEYS: [&str; 5] = ["app", "application", "app_name", "window", "program"];

const SERVER_KEYS: [&str; 3] = ["server", "mcp_server", "server_name"];

const FOLDER_KEYS: [&str; 3] = ["dir", "directory", "folder"];

const RECURSE_KEYS: [&str; 3] = ["recursive", "recurse", "recursively"];

const DIRECTORY_PROGRAMS: [&str; 4] = ["cd", "pushd", "set-location", "chdir"];

const UI_WORDS: [&str; 12] = [
    "computer", "click", "mouse", "keyboard", "screen", "window", "element", "button", "steps",
    "press", "key", "type",
];

const UI_PRESS_WORDS: [&str; 9] = [
    "submit", "send", "post", "pay", "purchase", "buy", "checkout", "publish", "order",
];

const UI_PRESS_LABELS: [&str; 6] = ["送信", "投稿", "購入", "支払", "注文を確定", "公開"];

const REACHING_WORDS: [&str; 10] = [
    "send", "publish", "upload", "post", "pay", "purchase", "delete", "remove", "trash", "transfer",
];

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
    ui: bool,
    pub(crate) press: Option<String>,
    /// The tool's own name deletes something.
    delete_words: bool,
}

impl Shape {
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
        // A file operation deletes a whole folder when a deleting tool asks to
        // recurse, or is pointed at a folder rather than a file.
        self.delete_words
            && !self.paths.is_empty()
            && (self.folder_path
                || recurses(&self.arguments)
                || self.paths.iter().any(|path| ends_with_folder(path)))
    }

    pub(crate) fn risk(&self, base: Risk) -> Risk {
        if self.sends() || self.deletes() || self.press.is_some() {
            Risk::External
        } else {
            base
        }
    }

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

    pub(crate) fn named_operation(&self) -> Option<(GrantKind, String)> {
        if self.runs_commands {
            return actions::granted_name(&self.command)
                .map(|operation| (GrantKind::Command, operation));
        }
        let operand = self.operand();
        (!operand.is_empty()).then_some((GrantKind::Tool, operand))
    }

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

    pub(crate) fn broadest(&self) -> Option<(GrantKind, String)> {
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

pub(crate) fn words_of(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    for chunk in name.split(|character: char| !character.is_alphanumeric()) {
        if !chunk.is_empty() {
            words.extend(split_case(chunk));
        }
    }
    words
}

fn split_case(chunk: &str) -> Vec<String> {
    let letters: Vec<char> = chunk.chars().collect();
    let mut words = Vec::new();
    let mut start = 0;
    for at in 1..letters.len() {
        let (before, here) = (letters[at - 1], letters[at]);
        let next = letters.get(at + 1).copied();
        if (before.is_lowercase() && here.is_uppercase())
            || (before.is_uppercase()
                && here.is_uppercase()
                && next.is_some_and(char::is_lowercase))
        {
            words.push(
                letters
                    .get(start..at)
                    .unwrap_or_default()
                    .iter()
                    .collect::<String>(),
            );
            start = at;
        }
    }
    words.push(
        letters
            .get(start..)
            .unwrap_or_default()
            .iter()
            .collect::<String>(),
    );
    words.iter().map(|word| word.to_lowercase()).collect()
}

fn pressed_label(arguments: &Value) -> Option<String> {
    let mut texts = Vec::new();
    collect_strings(arguments, &mut texts);
    texts.into_iter().find(|text| {
        words_of(text)
            .iter()
            .any(|word| UI_PRESS_WORDS.contains(&word.as_str()))
            || UI_PRESS_LABELS.iter().any(|label| text.contains(label))
    })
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

fn names_a_path(words: &[String], value: &Value) -> bool {
    words.iter().any(|word| PATH_WORDS.contains(&word.as_str()))
        || (words.iter().any(|word| SIDE_KEYS.contains(&word.as_str())) && looks_like_a_path(value))
}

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

fn first_string(arguments: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
}

fn ends_with_folder(path: &str) -> bool {
    path.ends_with('/') || path.ends_with('\\')
}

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

fn is_absolute(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with('~')
        || word.starts_with('\\')
        || word
            .char_indices()
            .nth(1)
            .is_some_and(|(_, second)| second == ':')
}

pub(crate) fn server_of(tool: &str) -> Option<String> {
    let rest = tool.strip_prefix("mcp_")?;
    let (server, _) = rest.split_once("__")?;
    (!server.is_empty()).then(|| server.to_owned())
}

pub(crate) fn bare_tool<'a>(server: &str, tool: &'a str) -> &'a str {
    let prefix = format!("mcp_{server}__");
    tool.strip_prefix(prefix.as_str()).unwrap_or(tool)
}

fn folder_of(path: &str) -> Option<String> {
    let normalized = normalize_path(path)?;
    let at = normalized.rfind('/')?;
    let folder = match at {
        0 => "/".to_owned(),
        at => normalized.get(..at)?.to_owned(),
    };
    Some(folder)
}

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

pub(crate) fn is_fs_root(normalized: &str) -> bool {
    normalized == "/" || (normalized.len() == 2 && normalized.ends_with(':'))
}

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
