//! What one program does, read from its words: whether it sends something
//! outside the machine, whether it deletes more than one file, whether it only
//! reports state, and the name one lasting grant gives it.
//!
//! The tables are short on purpose. They carry only what the design names
//! ([work](docs/design/work.md) 3-2), and a program that is not here is left to
//! the decision model, which is where an unknown program belongs. Every entry is
//! judged from the program's own words, so one segment's harmless flag never
//! excuses another segment's send.

use crate::shell::{
    Program, is_a_version_query, is_assignment, is_opaque, program, program_name, scan,
};

/// The commands whose subcommand is the whole operation, so a lasting grant may
/// name them in two words without allowing more than the person saw.
const PUSHERS: [&str; 7] = ["npm", "pnpm", "yarn", "cargo", "poetry", "gem", "twine"];

/// The verbs of [`PUSHERS`] that publish an artifact somewhere.
const PUBLISHING: [&str; 3] = ["publish", "upload", "push"];

/// The `gh` verbs that only read, so anything else sends.
const GH_READS: [&str; 9] = [
    "view", "list", "status", "diff", "checkout", "clone", "search", "checks", "watch",
];

/// The behaviour of one program: what it sends, deletes or only reports, read
/// from its own words so no segment can hide behind another.
impl Program {
    /// Whether the program sends something outside the machine.
    fn sends(&self) -> bool {
        let args = self.args.as_slice();
        match self.name.as_str() {
            "git" => git_subcommand(args) == Some("push"),
            "curl" | "wget" | "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm" => {
                requests_a_write(&self.name, args)
            }
            // A remote shell is a send: whatever it runs there leaves the
            // machine, and no rule here can read it.
            "scp" | "sftp" | "ssh" | "sendmail" | "mail" | "mailx" | "mutt" => true,
            "rsync" | "rclone" => copies_to_a_remote(&self.name, args),
            "docker" | "podman" => subcommands(args).any(is_a_push),
            "npm" | "pnpm" | "yarn" | "cargo" | "poetry" | "gem" | "twine" | "pip" => {
                publishes(args)
            }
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
            "rm" | "rmdir" | "rd" | "del" | "erase" | "remove-item" | "ri" => {
                recursive(args) || wildcard(args)
            }
            "git" => git_wipes(args),
            "format" | "wipefs" => true,
            name => name.starts_with("mkfs"),
        }
    }
}

/// Whether the command line sends something outside the machine: every segment
/// is judged on its own, so one segment's `--dry-run` never excuses another
/// segment's send.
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

/// Whether the command only reports state, so it passes anywhere.
///
/// A status command is one plain segment whose program is the first word: any
/// assignment in front of it, any wrapper, any global option other than `git
/// -C <dir>`, and a version flag that is not the only argument all disqualify.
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
        "ls" | "dir" | "pwd" | "cat" | "type" | "head" | "tail" | "wc" | "whoami" | "where"
        | "which" => true,
        // `date -s` sets the clock; only a plain report or a format passes.
        "date" => match args {
            [] => true,
            [only] => only.starts_with('+'),
            _ => false,
        },
        "git" => git_reads(args),
        "node" | "npm" | "pnpm" | "yarn" | "python" | "python3" | "rustc" | "deno" | "cargo" => {
            is_a_version_query(args)
        }
        _ => false,
    }
}

/// Whether a `git` call only reports state: `git` itself may step over a `-C
/// <dir>` and a `--no-pager`, and nothing may follow that writes a file or runs
/// a program of its own.
fn git_reads(args: &[String]) -> bool {
    let Some(sub) = git_read_subcommand(args) else {
        return false;
    };
    if args.iter().any(|word| writes_or_runs_a_program(word)) {
        return false;
    }
    matches!(sub, "status" | "log" | "diff" | "show")
}

/// Whether one `git` word makes the call write a file or run a program, which
/// no status command does on its own.
fn writes_or_runs_a_program(word: &str) -> bool {
    let lower = word.to_lowercase();
    lower.starts_with("--output")
        || lower.starts_with("--ext-diff")
        || lower.starts_with("--textconv")
}

/// The `git` subcommand a status command may carry: only `-C <dir>` and
/// `--no-pager` come before it, and every other global option disqualifies.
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

/// Whether a `git` call throws work away for good.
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

/// The words after the leading options, so `npm --silent publish` and `cargo
/// +nightly publish` still read as `publish`.
fn without_flags(words: &[String]) -> &[String] {
    match words
        .iter()
        .position(|word| !word.starts_with('-') && !word.starts_with('+'))
    {
        Some(at) => words.get(at..).unwrap_or_default(),
        None => &[],
    }
}

/// Every place the subcommand may start: the first word that is not an option,
/// and the next one too while the word before may be an option's value, so
/// `npm --prefix ./pkg publish` still reads as `publish`.
fn subcommands(words: &[String]) -> impl Iterator<Item = &[String]> {
    let mut rest = without_flags(words);
    let mut before = words.len() - rest.len();
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let found = rest;
        let valued = before
            .checked_sub(1)
            .and_then(|at| words.get(at))
            .is_some_and(|word| word.starts_with('-') && !word.contains('='));
        rest = if valued {
            without_flags(found.get(1..).unwrap_or_default())
        } else {
            &[]
        };
        before = words.len() - rest.len();
        Some(found)
    })
}

/// Whether the subcommand publishes or pushes an artifact somewhere, itself or
/// through a script of that name (`npm run publish`, `yarn npm publish`).
fn publishes(args: &[String]) -> bool {
    subcommands(args).any(|words| {
        let verb = match words.first().map(String::as_str) {
            Some("run" | "run-script" | "npm") => words.get(1),
            _ => words.first(),
        };
        verb.is_some_and(|verb| PUBLISHING.contains(&verb.as_str()))
    })
}

/// Whether a subcommand list pushes: `push`, `image push`, `compose push`, or a
/// build that pushes what it built.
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

/// Whether a `gh` call only reads. Every other verb of every group writes, so
/// `gh repo delete`, `gh pr close`, `gh api` and `gh secret set` are sends.
fn gh_reads(args: &[String]) -> bool {
    let args = match args {
        [flag, _, rest @ ..] if flag == "-R" || flag == "--repo" => rest,
        _ => args,
    };
    let words = without_flags(args);
    let reads = |word: Option<&String>| word.is_some_and(|word| GH_READS.contains(&word.as_str()));
    reads(words.first()) || reads(words.get(1))
}

/// Whether an `rsync` or `rclone` call copies to another machine.
fn copies_to_a_remote(name: &str, args: &[String]) -> bool {
    if name == "rclone" {
        let writes = subcommands(args).any(|words| {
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

/// Whether one `rsync` or `rclone` argument names another machine
/// (`host:path`, `remote:/backup`). A URL and a Windows drive are not one.
fn reaches_a_host(word: &str) -> bool {
    if word.contains("://") {
        return false;
    }
    let Some((host, _)) = word.split_once(':') else {
        return false;
    };
    host.len() > 1 && !host.contains(['/', '\\'])
}

/// Whether one HTTP request writes: a body flag of its own client, a writing
/// method, or one of curl's short bundles.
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

/// Whether one curl short-flag bundle uploads a body or names a writing method.
///
/// The method takes the rest of a bundle (`-XGET` is `GET`, `-sX POST` is `POST`
/// with the word after it), so only what comes before it is a flag: `-d`, `-F`
/// and `-T` upload, also bundled as `-sd @file`.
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

/// The method one word names, when it names one: `--method=POST`, `--method
/// POST`, `--request delete`, `-X POST`, `-Method Post`. `None` means the word
/// names no method at all.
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

/// Whether one HTTP method writes rather than reads.
fn is_a_write_method(method: &str) -> bool {
    matches!(
        method.to_lowercase().as_str(),
        "post" | "put" | "patch" | "delete"
    )
}

/// The letters of a short-flag bundle (`-sX` is `sX`), and nothing for a long
/// option or a bare word.
fn short_bundle(word: &str) -> Option<&str> {
    let rest = word.strip_prefix('-')?;
    (!rest.is_empty() && !rest.starts_with('-')).then_some(rest)
}

/// Whether a delete asks for recursion, in the POSIX spelling (`rm -r`), the
/// PowerShell one (`-Recurse`) or the Windows switch (`/s`).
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

/// Whether a word asks a `git clean` to go through with it: `-f`, and the `f` of
/// any bundle such as `-xdf` or `-dfx`.
fn forces(word: &str) -> bool {
    if word.eq_ignore_ascii_case("--force") {
        return true;
    }
    short_bundle(word).is_some_and(|letters| letters.contains('f'))
}

/// Whether a delete names a wildcard.
fn wildcard(args: &[String]) -> bool {
    args.iter()
        .any(|word| word.contains('*') || word.contains('?'))
}

/// The words one command line is made of, when it is one plain command the
/// plugin can read: the program's own name, then every word it was typed with,
/// arguments in their own case.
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

/// The name a lasting grant gives one command: the group when its subcommand is
/// the whole operation (`git push`, `cargo publish`, `gh pr create`), and
/// otherwise the command line exactly as the person typed it, so a grant never
/// covers more than the card showed.
///
/// Nothing is named for a chained or hidden command, which has no one operation
/// to point at.
pub(crate) fn granted_name(command: &str) -> Option<String> {
    let words = command_words(command)?;
    let group = [2, 3].into_iter().find_map(|length| {
        let candidate = words.get(..length)?;
        is_a_group(candidate).then(|| candidate.join(" "))
    });
    Some(group.unwrap_or_else(|| command.trim().to_owned()))
}

/// Whether a saved name stands for the commands that start with it, rather than
/// for exactly one command.
pub(crate) fn is_a_group_name(name: &str) -> bool {
    is_a_group(&group_words(name))
}

/// Whether one saved name names this command line.
///
/// A group is a prefix, matched word by word; anything else is the whole command,
/// matched only when every word is the same one, so a grant on `rm -r build`
/// never covers `rm -r build /home/u/Documents`.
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

/// The words one saved group name holds. A program name never holds a space, so
/// the words are simply the ones the name was joined from.
fn group_words(name: &str) -> Vec<String> {
    name.split_whitespace().map(str::to_owned).collect()
}

/// Whether these words are one of the groups whose subcommand is the operation.
fn is_a_group(words: &[String]) -> bool {
    let lower: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
    match lower.as_slice() {
        [program, verb] => {
            (program == "git" && verb == "push")
                || (PUSHERS.contains(&program.as_str()) && PUBLISHING.contains(&verb.as_str()))
                || (matches!(program.as_str(), "docker" | "podman") && verb == "push")
        }
        [program, group, verb] => {
            program == "gh" && !group.starts_with('-') && !verb.starts_with('-')
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sending_commands_are_recognized() {
        for command in [
            "git push origin main",
            "git -C /tmp push origin main",
            "git --git-dir=.git push",
            "git --no-pager push",
            r"C:\tools\git.exe push",
            "curl -d @file https://example.com",
            "curl -F file=@a.png https://example.com",
            "curl -T a.txt https://example.com",
            "curl -XPOST https://example.com",
            "curl -sX POST https://example.com",
            "curl -sd @file https://example.com",
            "curl --request delete https://example.com/x",
            "curl --json {} https://example.com",
            "wget --post-data=x https://example.com",
            "wget --method=POST https://example.com",
            "invoke-webrequest -uri https://x -method post",
            "invoke-restmethod -uri https://x -body '{}'",
            "docker push registry/ene",
            "scp a.txt host:/tmp",
            "sftp host",
            "ssh host rm -rf /var/www",
            "rsync -av a.txt host:/tmp",
            "rclone copy ./out remote:out",
            "rclone sync . remote:/backup",
            "npm publish",
            "npm.cmd publish",
            "npm --silent publish",
            "pnpm publish",
            "yarn publish",
            "cargo publish",
            "cargo +nightly publish",
            "twine upload dist/*",
            "gem push ene.gem",
            "gh pr create --fill",
            "gh release create v1",
            "gh pr merge 12",
            "gh repo delete ene",
            "gh pr close 3",
            "gh issue edit 3",
            "gh api /user",
            "gh secret set TOKEN",
            "gh workflow run ci",
            "sendmail -t",
            "mail -s hi someone",
        ] {
            assert!(sends(command), "{command}");
        }
    }

    #[test]
    fn a_command_that_sends_nothing_is_left_alone() {
        for command in [
            "git status",
            "git log --oneline",
            "git -C /tmp status",
            "curl https://example.com",
            "curl -XGET https://example.com",
            "curl -sSL https://x/y -o a.zip",
            "wget https://example.com",
            "rsync -av a.txt /tmp/",
            "rclone copy ./out ./backup",
            "npm install",
            "cargo build",
            "gh pr list",
            "gh pr view 3",
            "gh auth status",
            "docker ps",
            "ls -la",
            "echo git push",
            "git commit -m 'push it'",
        ] {
            assert!(!sends(command), "{command}");
        }
    }

    #[test]
    fn the_broad_deletes_are_recognized() {
        for command in [
            "rm -rf build",
            "rm -fr build",
            "rm -r build",
            "rm -R build",
            "rm --recursive build",
            "rm *",
            "del /s /q build",
            "del *.txt",
            "rd /s /q build",
            "rmdir /s build",
            "ri -Recurse build",
            "remove-item -recurse -force ./build",
            "git clean -fdx",
            "git clean -xdf",
            "git clean -dfx",
            "git clean --force",
            "git reset --hard origin/main",
            "git checkout .",
            "git restore .",
            "format d:",
            "mkfs.ext4 /dev/sdb1",
        ] {
            assert!(deletes(command), "{command}");
        }
        for command in [
            "rm a.txt",
            "rmdir build",
            "del a.txt",
            "git clean -n",
            "git reset --soft HEAD~1",
            "ls -la",
        ] {
            assert!(!deletes(command), "{command}");
        }
    }

    #[test]
    fn a_plain_status_command_passes_anywhere() {
        for command in [
            "ls -la",
            "dir",
            "cat notes.txt",
            "pwd",
            "git status",
            "git log --oneline -5",
            "git diff",
            "git show HEAD",
            "git -C /srv/x log --oneline",
            "git --no-pager diff",
            "date",
            "date +%Y",
            "cargo --version",
            "node --version",
            "npm --version",
            "python -V",
        ] {
            assert!(reads_status(command), "{command}");
        }
        for command in [
            "git branch -D main",
            "git remote add origin x",
            "git -c core.fsmonitor=./evil status",
            "git diff --output=/home/u/.bashrc",
            "git diff --ext-diff",
            "git log --textconv",
            "GIT_EXTERNAL_DIFF=./evil git diff",
            "sudo git status",
            "node evil.js -v",
            "node --version --eval x",
            "python x.py version",
            "npm run deploy version",
            "cargo check",
            "cargo check --config net.offline=false",
            "date -s 2020-01-01",
            "rm -rf build",
            "cargo test",
            "ls > out.txt",
            "git status && rm -rf build",
            "bash -c 'ls'",
            "python script.py",
        ] {
            assert!(!reads_status(command), "{command}");
        }
    }

    #[test]
    fn a_grant_names_a_group_or_the_whole_command() {
        for (command, name) in [
            ("git push origin main", "git push"),
            ("git push", "git push"),
            (r"C:\tools\git.exe push", "git push"),
            ("cargo +nightly publish", "cargo +nightly publish"),
            ("npm publish --tag next", "npm publish"),
            ("docker push registry/ene", "docker push"),
            ("gh pr create --fill", "gh pr create"),
            ("rm -r build", "rm -r build"),
            ("rm -r 'my build'", "rm -r 'my build'"),
            ("git commit -m x", "git commit -m x"),
        ] {
            assert_eq!(granted_name(command).as_deref(), Some(name), "{command}");
        }
        assert_eq!(
            granted_name("git push && git push"),
            None,
            "no one operation"
        );
        assert_eq!(granted_name("bash -c 'git push'"), None, "nothing is named");
    }

    #[test]
    fn a_grant_covers_no_more_than_its_own_words() {
        assert!(names("git push", "git push origin main"));
        assert!(!names("git push", "git pull"));
        assert!(
            !names("rm -r build", "rm -r build /home/u/Documents"),
            "a whole command is matched by equality, never by prefix"
        );
        assert!(
            !names("rm -r 'my build'", "rm -r my build"),
            "the words never share a value with another word list"
        );
        assert!(!names("rm -r build", "rm -r Build"), "the case is kept");
        assert!(names("gh pr create", "gh pr create --fill"));
        assert!(
            !names("gh pr create", "gh pr merge 3"),
            "one gh verb never stands for another"
        );
        assert!(is_a_group_name("git push"));
        assert!(!is_a_group_name("rm -r build"));
    }
}
