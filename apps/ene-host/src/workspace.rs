use crate::{
    actor::{Actor, Host},
    approval::Operation,
    error::denied,
    model::truncate,
};
use anyhow::{Context, Result, ensure};
use ene_core::policy::{PermissionIntent, Risk, Subject};
use ene_workspace::{Browse, Edit, EditArgs, ReadArgs, Search, Workspace as Files, WriteArgs};
use futures_util::future::BoxFuture;
use rig_core::{completion::ToolDefinition, message::ToolName};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::Read as _,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const TOOLS: &[&str] = &["read", "search", "edit", "write", "shell"];
/// Most matching lines one workspace search reports.
const SEARCH_RESULTS: NonZeroUsize = match NonZeroUsize::new(30) {
    Some(limit) => limit,
    None => NonZeroUsize::MIN,
};

pub(crate) struct Workspace {
    files: Arc<Files>,
    tasks: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read {
        path: PathBuf,
        start_line: Option<usize>,
        lines: Option<usize>,
    },
    Search {
        query: String,
        path: Option<PathBuf>,
    },
    Edit {
        path: PathBuf,
        old: String,
        new: String,
    },
    Write {
        path: PathBuf,
        text: String,
    },
    Shell {
        task: String,
    },
}

impl Workspace {
    pub(crate) fn from_env() -> Result<Option<Self>> {
        let Some(root) = std::env::var_os("ENE_WORKSPACE") else {
            return Ok(None);
        };
        let root = Path::new(&root).canonicalize()?;
        let task_file = std::env::var_os("ENE_WORKSPACE_TASKS");
        let tasks = if let Some(path) = task_file {
            let path = Path::new(&path).canonicalize()?;
            ensure!(
                !path.starts_with(&root),
                "workspace task configuration must be outside the work directory"
            );
            let mut json = Vec::new();
            std::fs::File::open(path)?
                .take(65_537)
                .read_to_end(&mut json)?;
            ensure!(
                json.len() <= 65_536,
                "workspace task configuration is too large"
            );
            serde_json::from_slice(&json)?
        } else {
            BTreeMap::new()
        };
        Ok(Some(Self::new(&root, tasks)?))
    }

    fn new(root: &Path, tasks: BTreeMap<String, Vec<String>>) -> Result<Self> {
        let files = Files::open(root)?;
        if tasks.len() > 32
            || tasks.iter().any(|(name, argv)| {
                name.is_empty()
                    || name.len() > 80
                    || argv.is_empty()
                    || argv[0].trim().is_empty()
                    || argv.len() > 48
                    || argv
                        .iter()
                        .any(|argument| argument.len() > 1024 || argument.contains('\0'))
            })
        {
            anyhow::bail!("invalid workspace task configuration");
        }
        Ok(Self {
            files: Arc::new(files),
            tasks,
        })
    }

    pub(crate) fn handles(name: &str) -> bool {
        TOOLS.contains(&name)
    }

    pub(crate) fn definitions(&self) -> Result<Vec<ToolDefinition>> {
        let path =
            json!({"type":"string","description":"Relative path under the configured workspace"});
        let text = json!({"type":"string","maxLength":32768});
        let mut specs = vec![
            (
                "read",
                "Read lines from a UTF-8 file",
                json!({"path":path,"start_line":{"type":"integer","minimum":1},"lines":{"type":"integer","minimum":1,"maximum":200}}),
                vec!["path"],
            ),
            (
                "search",
                "Find a literal string in workspace text files",
                json!({"query":{"type":"string","minLength":1,"maxLength":512},"path":path}),
                vec!["query"],
            ),
            (
                "edit",
                "Replace one exact unique text match in an existing file",
                json!({"path":path,"old":text,"new":text}),
                vec!["path", "old", "new"],
            ),
            (
                "write",
                "Create a UTF-8 file in an existing directory",
                json!({"path":path,"text":text}),
                vec!["path", "text"],
            ),
        ];
        if !self.tasks.is_empty() {
            specs.push((
                "shell",
                "Run a user-configured project command and report its exit status and output",
                json!({"task":{"type":"string","enum":self.tasks.keys().collect::<Vec<_>>()}}),
                vec!["task"],
            ));
        }
        specs.into_iter().map(|(name, description, properties, required)| {
            Ok(ToolDefinition::new(ToolName::new(name)?, description,
                json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})))
        }).collect()
    }

    pub(crate) async fn invoke(
        &self,
        host: &Host,
        operation: &Operation,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<String> {
        ensure!(
            !arguments.contains_key("operation"),
            "invalid workspace arguments"
        );
        let mut request = arguments.clone();
        request.insert("operation".into(), json!(name));
        let request: Request = serde_json::from_value(Value::Object(request))?;
        let risk = match &request {
            Request::Read { .. } | Request::Search { .. } => Risk::ReadOnly,
            Request::Edit { .. } | Request::Write { .. } | Request::Shell { .. } => Risk::Write,
        };
        let mut subjects = subjects(&request);
        let mut argv = None;
        let mut arguments = arguments;
        if let Request::Shell { task } = &request {
            let recipe = self
                .tasks
                .get(task)
                .context("workspace task not configured")?;
            arguments.insert("argv".into(), json!(recipe));
            subjects.push(Subject::Command(recipe.clone()));
            argv = Some(recipe);
        }
        let previous = if let Request::Edit { path, .. } = &request {
            let path = path.clone();
            // The approval is bound to the version the companion is editing.
            let current = blocking(&self.files, move |files| text(files, &path)).await?;
            let hash = crate::store::fingerprint(&current)?;
            arguments.insert("previous_sha256".into(), json!(hash));
            Some(current)
        } else {
            None
        };
        let tool = format!("work.{name}");
        let mut intent = PermissionIntent::new(
            format!("workspace/{}", self.files.path().display()),
            tool.clone(),
            arguments,
        )?
        .risk(risk)
        .title(title_of(&request))
        .receiver_label("ホストの作業フォルダー");
        for subject in subjects {
            intent = intent.subject(subject);
        }
        crate::approval::guarded(host, operation, intent, nothing, move |()| async move {
            let cancel = &operation.cancel;
            if let Some(argv) = argv {
                let (program, args) = argv.split_first().context("workspace task is empty")?;
                let task = crate::process::run_task(program, args, self.files.path());
                return tokio::select! {
                    () = cancel.cancelled() => Err(denied("work stopped")),
                    result = tokio::time::timeout(Duration::from_secs(60), task) => result?,
                };
            }
            let cancel = cancel.clone();
            blocking(&self.files, move |files| {
                ensure!(!cancel.is_cancelled(), "work stopped");
                dispatch(files, request, previous.as_deref())
            })
            .await
        })
        .await
    }
}

/// A workspace call changes nothing on the actor before it runs: the file
/// capability is the receiver the approval was verified against.
fn nothing<'a>(_: &'a mut Actor) -> BoxFuture<'a, Result<()>> {
    Box::pin(async { Ok(()) })
}

/// The things a request acts on, as this tool declares them: every path it
/// names, and the command a shell task runs. A rule pattern only ever sees
/// these, never an argument name.
fn subjects(request: &Request) -> Vec<Subject> {
    match request {
        Request::Read { path, .. } | Request::Edit { path, .. } | Request::Write { path, .. } => {
            vec![path_of(path)]
        }
        Request::Search { path, .. } => path.iter().map(|path| path_of(path)).collect(),
        Request::Shell { .. } => Vec::new(),
    }
}

fn path_of(path: &Path) -> Subject {
    Subject::Path(path.display().to_string())
}

/// The card's title for one workspace operation, in the words a person reads.
fn title_of(request: &Request) -> &'static str {
    match request {
        Request::Read { .. } => "ファイルを読む",
        Request::Edit { .. } => "ファイルを編集",
        Request::Write { .. } => "ファイルを書く",
        Request::Search { .. } => "ファイルを検索",
        Request::Shell { .. } => "コマンドを実行",
    }
}

/// Runs one blocking workspace operation against the shared capability.
async fn blocking<T, F>(files: &Arc<Files>, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Files) -> Result<T> + Send + 'static,
{
    let files = files.clone();
    tokio::task::spawn_blocking(move || work(&files)).await?
}

/// Reads a workspace file as UTF-8 text through the shared capability.
fn text(files: &Files, path: &Path) -> Result<String> {
    let bytes = files.load(path)?;
    String::from_utf8(bytes).context("workspace file is not UTF-8")
}

fn dispatch(files: &Files, request: Request, previous: Option<&str>) -> Result<String> {
    match request {
        Request::Read {
            path,
            start_line,
            lines,
        } => {
            let offset = start_line.unwrap_or(1);
            let limit = lines.unwrap_or(120);
            ensure!((1..=200).contains(&limit), "invalid line range");
            let offset = NonZeroUsize::new(offset).context("invalid line range")?;
            let limit = NonZeroUsize::new(limit).context("invalid line range")?;
            let output = files.read(&ReadArgs {
                path: path.clone(),
                offset,
                limit,
            })?;
            let first = offset.get();
            let selected = output
                .text
                .lines()
                .enumerate()
                .map(|(index, line)| format!("{}: {}", first + index, truncate(line, 1000)))
                .collect::<Vec<_>>();
            Ok(json!({"path":path,"lines":selected}).to_string())
        }
        Request::Search { query, path } => {
            ensure!(
                !query.is_empty() && query.len() <= 512,
                "invalid search query"
            );
            let browse = Browse {
                path: path.unwrap_or_else(|| PathBuf::from(".")),
                limit: SEARCH_RESULTS,
            };
            let regex = regex::Regex::new(&regex::escape(&query))?;
            let found = files.search(
                &browse,
                Search::Grep {
                    regex: &regex,
                    glob: None,
                },
            )?;
            Ok(serde_json::to_string(&found)?)
        }
        Request::Edit { path, old, new } => {
            let previous = previous.context("approved file version missing")?;
            let written = files.edit(&EditArgs {
                path,
                edits: vec![Edit {
                    old_text: old,
                    new_text: new,
                }],
                revision: ene_workspace::revision(previous.as_bytes()),
            })?;
            Ok(json!({"edited":written.path}).to_string())
        }
        Request::Write { path, text } => {
            let written = files.write(&WriteArgs {
                path,
                content: text,
                revision: None,
            })?;
            Ok(json!({"created":written.path}).to_string())
        }
        Request::Shell { .. } => anyhow::bail!("task execution uses the process runner"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(files: &Files, query: &str, path: Option<&str>) -> Result<Value> {
        let request = Request::Search {
            query: query.to_owned(),
            path: path.map(PathBuf::from),
        };
        Ok(serde_json::from_str(&dispatch(files, request, None)?)?)
    }

    #[test]
    fn search_finds_literal_lines_through_the_shared_workspace_scanner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        std::fs::create_dir(root.join("src"))?;
        std::fs::write(root.join("src/lib.rs"), "fn a() {}\nlet x = a.b;\naxb\n")?;
        std::fs::write(root.join(".env"), "a.b secret\n")?;
        std::fs::write(root.join("blob.bin"), b"a.b\0")?;
        let files = Files::open(root)?;

        // The query is literal: `.` matches only a dot, and protected or
        // binary files never contribute a line.
        let found = search(&files, "a.b", None)?;
        let entries = found["entries"].as_array().context("entries")?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], "src/lib.rs");
        assert_eq!(entries[0]["line"], 2);
        assert_eq!(entries[0]["text"], "let x = a.b;");
        assert_eq!(found["truncated"], false);

        let scoped = search(&files, "a.b", Some("src"))?;
        assert_eq!(scoped["entries"], found["entries"]);
        assert!(search(&files, "a.b", Some("..")).is_err());
        assert!(search(&files, "", None).is_err());
        Ok(())
    }

    #[test]
    fn search_stops_at_the_result_limit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("many.txt"), "needle\n".repeat(40))?;
        let files = Files::open(directory.path())?;
        let found = search(&files, "needle", None)?;
        let entries = found["entries"].as_array().context("entries")?;
        assert_eq!(entries.len(), SEARCH_RESULTS.get());
        assert_eq!(found["truncated"], true);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn search_refuses_a_start_path_through_a_link() -> Result<()> {
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("secret.txt"), "needle\n")?;
        let directory = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), directory.path().join("out"))?;
        let files = Files::open(directory.path())?;
        assert!(search(&files, "needle", Some("out")).is_err());
        Ok(())
    }
}
