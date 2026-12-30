//! Reading one shell command line. Everything this module cannot read with
//! certainty is opaque, and an opaque command reaches the decision model.

/// The quote a command line is inside of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Scanned {
    /// One entry per command the shell would run on its own.
    pub(crate) segments: Vec<Vec<String>>,
    pub(crate) chained: bool,
    /// A bare `<` or `>` redirects somewhere.
    pub(crate) redirection: bool,
    /// Every quote is closed.
    pub(crate) balanced: bool,
}

impl Scanned {
    pub(crate) fn alone(&self) -> Option<&[String]> {
        if self.chained || self.redirection || !self.balanced {
            return None;
        }
        self.segments.first().map(Vec::as_slice)
    }
}

pub(crate) fn scan(command: &str) -> Scanned {
    let mut read = Scanned::default();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = Quote::None;
    let mut split = false;
    for character in command.chars() {
        let fresh = !started;
        match quote {
            Quote::Single | Quote::Double => {
                if matches!(
                    (quote, character),
                    (Quote::Single, '\'') | (Quote::Double, '"')
                ) {
                    quote = Quote::None;
                } else {
                    word.push(character);
                }
                started = true;
            }
            Quote::None => match character {
                '\'' => {
                    quote = Quote::Single;
                    started = true;
                }
                '"' => {
                    quote = Quote::Double;
                    started = true;
                }
                ';' | '|' | '&' | '\n' | '\r' | '(' | ')' => {
                    flush(&mut words, &mut word, &mut started);
                    if !words.is_empty() {
                        read.segments.push(std::mem::take(&mut words));
                    }
                    split = true;
                }
                '<' | '>' => {
                    read.redirection = true;
                    flush(&mut words, &mut word, &mut started);
                }
                character if character.is_whitespace() => {
                    flush(&mut words, &mut word, &mut started);
                }
                character => {
                    word.push(character);
                    started = true;
                }
            },
        }
        // A word that starts after a separator runs another command.
        if fresh && started && split {
            read.chained = true;
            split = false;
        }
    }
    flush(&mut words, &mut word, &mut started);
    if !words.is_empty() {
        read.segments.push(words);
    }
    read.balanced = quote == Quote::None;
    read
}

fn flush(words: &mut Vec<String>, word: &mut String, started: &mut bool) {
    if *started {
        words.push(std::mem::take(word));
        *started = false;
    }
}

pub(crate) fn is_opaque(command: &str, posix: bool) -> bool {
    let text = command.trim();
    if text.is_empty() {
        return false;
    }
    if ["$(", "`", "<(", ">(", "<<", "${"]
        .iter()
        .any(|mark| text.contains(mark))
    {
        return true;
    }
    let scanned = scan(text);
    if !scanned.balanced {
        return true;
    }
    scanned.segments.iter().any(|segment| hides(segment, posix))
}

fn hides(words: &[String], posix: bool) -> bool {
    let mut wrapped = false;
    for word in words {
        if is_assignment(word) || is_prefix_word(word) {
            continue;
        }
        // A wrapper's own flags and durations are only placeable when there is
        // none at all, so `sudo -n git push` and `sudo nice -n 5 git push` stay
        // opaque.
        if holds_a_variable(word) || (wrapped && !is_a_program_word(word)) {
            return true;
        }
        if !is_wrapper(&program_name(word)) {
            break;
        }
        wrapped = true;
    }
    if posix && words.iter().any(|word| word.contains('\\')) {
        return true;
    }
    program(words).is_some_and(|program| program.hides_its_code())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Program {
    pub(crate) name: String,
    pub(crate) args: Vec<String>,
}

impl Program {
    fn hides_its_code(&self) -> bool {
        let args = self.args.as_slice();
        if is_a_version_query(args) {
            return false;
        }
        match self.name.as_str() {
            name if ALWAYS_HIDDEN.contains(&name) => true,
            "deno" if args.first().is_some_and(|word| word == "eval") => true,
            "find" => args
                .iter()
                .any(|word| FINDS_AND_RUNS.contains(&word.to_lowercase().as_str())),
            "powershell" | "pwsh" => !only_a_script_file(args),
            name if is_an_interpreter(name) => {
                args.iter().any(|word| is_inline_flag(word)) || !names_a_script(args)
            }
            _ => false,
        }
    }
}

const ALWAYS_HIDDEN: [&str; 5] = ["eval", "xargs", "invoke-expression", "iex", "start"];

const FINDS_AND_RUNS: [&str; 5] = ["-exec", "-execdir", "-ok", "-okdir", "-delete"];

const WRAPPERS: [&str; 14] = [
    "sudo", "doas", "env", "nice", "ionice", "nohup", "setsid", "stdbuf", "winpty", "busybox",
    "time", "command", "exec", "timeout",
];

const PREFIX_WORDS: [&str; 15] = [
    "{", "}", "!", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "for",
    "case", "esac",
];

const INTERPRETERS: [&str; 14] = [
    "sh", "bash", "zsh", "dash", "fish", "ksh", "cmd", "python", "node", "deno", "bun", "perl",
    "ruby", "php",
];

const POWERSHELL_QUIET: [&str; 6] = [
    "-noprofile",
    "--noprofile",
    "-noninteractive",
    "--noninteractive",
    "-nologo",
    "--nologo",
];

pub(crate) fn program(words: &[String]) -> Option<Program> {
    for (at, word) in words.iter().enumerate() {
        if is_assignment(word) || is_prefix_word(word) {
            continue;
        }
        let name = program_name(word);
        if is_wrapper(&name) {
            continue;
        }
        return Some(Program {
            name,
            args: words.get(at + 1..).unwrap_or_default().to_vec(),
        });
    }
    None
}

pub(crate) fn program_name(word: &str) -> String {
    let word = word.trim_matches(|character| matches!(character, '"' | '\''));
    let name = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem.to_owned();
        }
    }
    name
}

pub(crate) fn holds_a_variable(word: &str) -> bool {
    if word.contains('$') {
        return true;
    }
    let mut parts = word.split('%').skip(1);
    match (parts.next(), parts.next()) {
        (Some(name), Some(_)) => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
        }
        _ => false,
    }
}

pub(crate) fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn is_prefix_word(word: &str) -> bool {
    PREFIX_WORDS.contains(&word.to_lowercase().as_str())
}

fn is_wrapper(name: &str) -> bool {
    WRAPPERS.contains(&name)
}

fn is_a_program_word(word: &str) -> bool {
    !word.starts_with('-') && !word.starts_with(|character: char| character.is_ascii_digit())
}

pub(crate) fn is_a_version_query(args: &[String]) -> bool {
    match args {
        [only] => matches!(
            only.to_lowercase().as_str(),
            "--version" | "-version" | "-v"
        ),
        _ => false,
    }
}

fn names_a_script(args: &[String]) -> bool {
    args.iter()
        .any(|word| word != "-" && !word.starts_with('-'))
}

fn only_a_script_file(args: &[String]) -> bool {
    let mut words = args.iter().map(|word| word.to_lowercase());
    while let Some(word) = words.next() {
        match word.as_str() {
            quiet if POWERSHELL_QUIET.contains(&quiet) => {}
            "-executionpolicy" | "--executionpolicy" | "-ep" => {
                words.next();
            }
            policy if policy.starts_with("-executionpolicy=") => {}
            "-file" | "--file" | "-f" => {
                return words.next().is_some_and(|script| !script.starts_with('-'));
            }
            _ => return false,
        }
    }
    false
}

/// Whether the word hands an interpreter code instead of a script: the flag
/// itself, or a short bundle carrying it after another letter (`-lc`). A word that
/// only starts like one (`-ex`, `--evaluate`, `/code/app.py`) is not that flag.
fn is_inline_flag(word: &str) -> bool {
    let lower = word.to_lowercase();
    let name = lower.split([':', '=']).next().unwrap_or_default();
    if ["-c", "-e", "-p", "--eval", "--print", "/c", "/k"].contains(&name) {
        return true;
    }
    lower.strip_prefix('-').is_some_and(|rest| {
        rest.len() <= 6
            && rest.chars().all(|letter| letter.is_ascii_alphanumeric())
            && rest
                .chars()
                .skip(1)
                .any(|letter| matches!(letter, 'c' | 'e' | 'p'))
    })
}

fn is_an_interpreter(name: &str) -> bool {
    let stem =
        name.trim_end_matches(|character: char| character.is_ascii_digit() || character == '.');
    INTERPRETERS.contains(&stem)
}
