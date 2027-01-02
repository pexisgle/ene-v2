//! What one program does, read from its words. A program the tables do not name
//! is left to the decision model, which is where an unknown program belongs.

use super::shell::{
    Program, is_a_version_query, is_assignment, is_opaque, program, program_name, scan,
};

const PUSHERS: [&str; 7] = ["npm", "pnpm", "yarn", "cargo", "poetry", "gem", "twine"];

const PUBLISHING: [&str; 3] = ["publish", "upload", "push"];

/// The `gh` verbs that only read, so anything else sends.
const GH_READS: [&str; 9] = [
    "view", "list", "status", "diff", "checkout", "clone", "search", "checks", "watch",
];

const SENDERS: [&str; 7] = ["scp", "sftp", "ssh", "sendmail", "mail", "mailx", "mutt"];

/// The HTTP clients whose own arguments say whether they write.
const CLIENTS: [&str; 6] = [
    "curl",
    "wget",
    "invoke-webrequest",
    "invoke-restmethod",
    "iwr",
    "irm",
];

const COPYERS: [&str; 2] = ["rsync", "rclone"];

const CONTAINERS: [&str; 2] = ["docker", "podman"];

const REMOVERS: [&str; 7] = ["rm", "rmdir", "rd", "del", "erase", "remove-item", "ri"];

const REPORTERS: [&str; 11] = [
    "ls", "dir", "pwd", "cat", "type", "head", "tail", "wc", "whoami", "where", "which",
];

const VERSIONED: [&str; 9] = [
    "node", "npm", "pnpm", "yarn", "python", "python3", "rustc", "deno", "cargo",
];

impl Program {
    /// Whether the program sends something outside the machine.
    fn sends(&self) -> bool {
        let args = self.args.as_slice();
        match self.name.as_str() {
            "git" => git_subcommand(args) == Some("push"),
            name if CLIENTS.contains(&name) => requests_a_write(name, args),
            name if SENDERS.contains(&name) => true,
            name if COPYERS.contains(&name) => copies_to_a_remote(name, args),
            name if CONTAINERS.contains(&name) => verb_slices(args).any(is_a_push),
            name if name == "pip" || PUSHERS.contains(&name) => publishes(args),
            // Every `gh` verb writes unless it is one of the reading ones, which
            // is the way round that cannot miss a new verb.
            "gh" => !gh_reads(args),
            _ => false,
        }
    }

    /// Whether the program deletes more than one file.
    fn deletes(&self) -> bool {
        let args = self.args.as_slice();
        match self.name.as_str() {
            name if REMOVERS.contains(&name) => recursive(args) || wildcard(args),
            "git" => git_wipes(args),
            "format" | "wipefs" => true,
            name => name.starts_with("mkfs"),
        }
    }
}

pub(crate) fn sends(command: &str) -> bool {
    scan(command)
        .segments
        .iter()
        .any(|segment| program(segment).is_some_and(|program| program.sends()))
}

/// Whether the command line deletes more than one file.
pub(crate) fn deletes(command: &str) -> bool {
    scan(command)
        .segments
        .iter()
        .any(|segment| program(segment).is_some_and(|program| program.deletes()))
}

pub(crate) fn reads_status(command: &str) -> bool {
    if is_opaque(command, false) {
        return false;
    }
    let scanned = scan(command);
    let Some(segment) = scanned.alone() else {
        return false;
    };
    if segment.iter().any(|word| is_assignment(word)) {
        return false;
    }
    let Some(program) = program(segment) else {
        return false;
    };
    if segment
        .first()
        .is_none_or(|first| program_name(first) != program.name)
    {
        return false;
    }
    let args = program.args.as_slice();
    match program.name.as_str() {
        // `date -s` sets the clock; only a plain report or a format passes.
        "date" => match args {
            [] => true,
            [only] => only.starts_with('+'),
            _ => false,
        },
        "git" => git_reads(args),
        name => {
            REPORTERS.contains(&name) || (VERSIONED.contains(&name) && is_a_version_query(args))
        }
    }
}

fn git_reads(args: &[String]) -> bool {
    let Some(sub) = git_read_subcommand(args) else {
        return false;
    };
    if args.iter().any(|word| writes_or_runs_a_program(word)) {
        return false;
    }
    matches!(sub, "status" | "log" | "diff" | "show")
}

fn writes_or_runs_a_program(word: &str) -> bool {
    let lower = word.to_lowercase();
    lower.starts_with("--output")
        || lower.starts_with("--ext-diff")
        || lower.starts_with("--textconv")
}

fn git_read_subcommand(args: &[String]) -> Option<&str> {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        match word.as_str() {
            "-C" => at += 2,
            "--no-pager" => at += 1,
            other if other.starts_with('-') || is_assignment(other) => return None,
            other => return Some(other),
        }
    }
    None
}

/// The `git` subcommand, with the global options in front of it stepped over.
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        let lower = word.to_lowercase();
        if matches!(
            lower.as_str(),
            "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
        ) {
            at += 2;
        } else if lower.starts_with('-') {
            at += 1;
        } else {
            return args.get(at).map(String::as_str);
        }
    }
    None
}

fn git_wipes(args: &[String]) -> bool {
    let Some(sub) = git_subcommand(args) else {
        return false;
    };
    let rest = without_flags(args);
    let rest = rest.get(1..).unwrap_or_default();
    match sub {
        "clean" => rest.iter().any(|word| forces(word)),
        "reset" => rest.iter().any(|word| word == "--hard"),
        "checkout" | "restore" => rest.iter().any(|word| word == "." || word == ".."),
        "branch" => {
            rest.iter().any(|word| word == "-D")
                || (rest.iter().any(|word| word == "-d" || word == "--delete")
                    && rest.iter().any(|word| forces(word)))
        }
        "stash" => rest.iter().any(|word| word == "clear"),
        _ => false,
    }
}

fn without_flags(words: &[String]) -> &[String] {
    let at = words.iter().position(|word| !starts_an_option(word));
    words.get(at.unwrap_or(words.len())..).unwrap_or_default()
}

/// Every place the subcommand may start: the first word that is no option, and
/// the next one while the word before may be an option's value, so
/// `npm --prefix ./pkg publish` reads as `publish` and `cargo test push` does not.
fn verb_slices(words: &[String]) -> impl Iterator<Item = &[String]> {
    let mut may_start = true;
    words
        .iter()
        .enumerate()
        .filter(|(_, word)| !starts_an_option(word))
        .map_while(move |(at, _)| {
            let starts = may_start;
            may_start = at
                .checked_sub(1)
                .and_then(|before| words.get(before))
                .is_some_and(|before| before.starts_with('-') && !before.contains('='));
            starts.then(|| words.get(at..)).flatten()
        })
}

fn starts_an_option(word: &str) -> bool {
    word.starts_with('-') || word.starts_with('+')
}

fn publishes(args: &[String]) -> bool {
    verb_slices(args).any(|words| {
        let verb = match words.first().map(String::as_str) {
            Some("run" | "run-script" | "npm") => words.get(1),
            _ => words.first(),
        };
        verb.is_some_and(|verb| PUBLISHING.contains(&verb.as_str()))
    })
}

fn is_a_push(words: &[String]) -> bool {
    let Some(first) = words.first().map(String::as_str) else {
        return false;
    };
    if first == "push" {
        return true;
    }
    words.iter().any(|word| word == "--push")
        || (matches!(first, "image" | "container" | "manifest" | "compose")
            && words.iter().any(|word| word == "push"))
}

fn gh_reads(args: &[String]) -> bool {
    let args = match args {
        [flag, _, rest @ ..] if flag == "-R" || flag == "--repo" => rest,
        _ => args,
    };
    let words = without_flags(args);
    let reads = |word: Option<&String>| word.is_some_and(|word| GH_READS.contains(&word.as_str()));
    reads(words.first()) || reads(words.get(1))
}

fn copies_to_a_remote(name: &str, args: &[String]) -> bool {
    if name == "rclone" {
        let writes = verb_slices(args).any(|words| {
            matches!(
                words.first().map(String::as_str),
                Some("copy" | "sync" | "move" | "copyto" | "moveto" | "delete")
            )
        });
        if !writes {
            return false;
        }
    }
    args.iter().any(|word| reaches_a_host(word))
}

fn reaches_a_host(word: &str) -> bool {
    if word.contains("://") {
        return false;
    }
    let Some((host, _)) = word.split_once(':') else {
        return false;
    };
    host.len() > 1 && !host.contains(['/', '\\'])
}

fn requests_a_write(program: &str, args: &[String]) -> bool {
    let bodies: &[&str] = match program {
        "curl" => &["--data", "--form", "--json", "--upload-file"],
        "wget" => &["--post-data", "--post-file", "--body-data", "--body-file"],
        _ => &["-body", "-infile"],
    };
    (0..args.len()).any(|at| {
        let word = args.get(at).map_or("", String::as_str);
        bodies
            .iter()
            .any(|name| word.to_lowercase().starts_with(name))
            || named_method(args, at) == Some(true)
            || short_bundle(word).is_some_and(|letters| uploads(letters, args.get(at + 1)))
    })
}

fn uploads(letters: &str, next: Option<&String>) -> bool {
    let (flags, method) = match letters.split_once(|letter: char| letter.eq_ignore_ascii_case(&'x'))
    {
        Some((flags, method)) => (flags, Some(method.trim_start_matches(['=', ':', ' ']))),
        None => (letters, None),
    };
    if flags
        .chars()
        .any(|letter| matches!(letter, 'd' | 'F' | 'T'))
    {
        return true;
    }
    match method {
        Some("") => next.is_some_and(|next| is_a_write_method(next)),
        Some(method) => is_a_write_method(method),
        None => false,
    }
}

fn named_method(args: &[String], at: usize) -> Option<bool> {
    let word = args.get(at)?;
    let lower = word.to_lowercase();
    let rest = ["--method", "--request", "-method", "-x"]
        .iter()
        .find_map(|name| lower.strip_prefix(name))?;
    let rest = rest.trim_start_matches(['=', ':', ' ']);
    Some(if rest.is_empty() {
        args.get(at + 1).is_some_and(|next| is_a_write_method(next))
    } else {
        is_a_write_method(rest)
    })
}

fn is_a_write_method(method: &str) -> bool {
    matches!(
        method.to_lowercase().as_str(),
        "post" | "put" | "patch" | "delete"
    )
}

fn short_bundle(word: &str) -> Option<&str> {
    let rest = word.strip_prefix('-')?;
    (!rest.is_empty() && !rest.starts_with('-')).then_some(rest)
}

fn recursive(args: &[String]) -> bool {
    args.iter().any(|word| {
        let lower = word.to_lowercase();
        if lower == "--recursive" || lower == "--recurse" || lower == "-recurse" {
            return true;
        }
        if lower.starts_with("/s") {
            return true;
        }
        short_bundle(word).is_some_and(|letters| letters.contains('r') || letters.contains('R'))
    })
}

fn forces(word: &str) -> bool {
    if word.eq_ignore_ascii_case("--force") {
        return true;
    }
    short_bundle(word).is_some_and(|letters| letters.contains('f'))
}

fn wildcard(args: &[String]) -> bool {
    args.iter()
        .any(|word| word.contains('*') || word.contains('?'))
}

pub(crate) fn command_words(command: &str) -> Option<Vec<String>> {
    if is_opaque(command, false) {
        return None;
    }
    let scanned = scan(command);
    let segment = scanned.alone()?;
    let program = program(segment)?;
    let mut words = vec![program.name.clone()];
    words.extend(program.args.iter().cloned());
    Some(words)
}

pub(crate) fn granted_name(command: &str) -> Option<String> {
    let words = command_words(command)?;
    let group = [2, 3].into_iter().find_map(|length| {
        let candidate = words.get(..length)?;
        is_a_group(candidate).then(|| candidate.join(" "))
    });
    Some(group.unwrap_or_else(|| command.trim().to_owned()))
}

pub(crate) fn is_a_group_name(name: &str) -> bool {
    is_a_group(&group_words(name))
}

pub(crate) fn names(name: &str, command: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    if is_a_group_name(name) {
        return command_words(command).is_some_and(|words| words.starts_with(&group_words(name)));
    }
    name == command.trim()
}

fn group_words(name: &str) -> Vec<String> {
    name.split_whitespace().map(str::to_owned).collect()
}

fn is_a_group(words: &[String]) -> bool {
    let lower: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
    match lower.as_slice() {
        [program, verb] => {
            (program == "git" && verb == "push")
                || (PUSHERS.contains(&program.as_str()) && PUBLISHING.contains(&verb.as_str()))
                || (CONTAINERS.contains(&program.as_str()) && verb == "push")
        }
        [program, group, verb] => {
            program == "gh" && !group.starts_with('-') && !verb.starts_with('-')
        }
        _ => false,
    }
}
