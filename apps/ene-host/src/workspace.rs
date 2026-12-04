use crate::{actor::Host, approval::Operation, error::denied, model::truncate};
use anyhow::{Context, Result, ensure};
use ene_core::policy::{Action, Effect, Target};
use ene_workspace::{Edit, EditArgs, ReadArgs, Workspace as Files, WriteArgs};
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
use tokio_util::sync::CancellationToken;

const TOOLS: &[&str] = &["read", "search", "edit", "write", "shell"];

pub(crate) struct Workspace {
    files: Arc<Files>,
    tasks: BTreeMap<String, Vec<String>>,
    revision: String,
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
        let revision = crate::store::fingerprint(&(files.path(), &tasks))?;
        Ok(Self {
            files: Arc::new(files),
            tasks,
            revision,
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
        let effect = match request {
            Request::Read { .. } | Request::Search { .. } => Effect::Read,
            Request::Edit { .. } | Request::Write { .. } => Effect::Write,
            Request::Shell { .. } => Effect::Execute,
        };
        let mut argv = None;
        let mut arguments = arguments;
        if let Request::Shell { task } = &request {
            let recipe = self
                .tasks
                .get(task)
                .context("workspace task not configured")?;
            arguments.insert("argv".into(), json!(recipe));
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
        let action = Action::new(
            Target {
                receiver: format!("workspace/{}", self.files.path().display()),
                revision: self.revision.clone(),
                operation: tool.clone(),
                effect,
                device: None,
            },
            arguments,
        )?;
        let authorization = host.authorize(operation, action.clone()).await?;
        crate::plugins::observe_tool(host, operation, &tool, None).await;
        let result = async {
            host.verify_authorization(operation.clone(), action, authorization)
                .await?;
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
                dispatch(files, request, previous.as_deref(), &cancel)
            })
            .await
        }
        .await;
        crate::plugins::observe_tool(host, operation, &tool, Some(result.is_err())).await;
        result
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

fn dispatch(
    files: &Files,
    request: Request,
    previous: Option<&str>,
    cancel: &CancellationToken,
) -> Result<String> {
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
            if let Some(path) = &path {
                ene_workspace::safe_path(path)?;
            }
            let root = files.path();
            let base = path.map_or_else(|| root.to_owned(), |path| root.join(path));
            let mut matches = Vec::new();
            for entry in ignore::WalkBuilder::new(base)
                .follow_links(false)
                .max_filesize(Some(ene_workspace::FILE_LIMIT as u64))
                .build()
                .take(10_000)
            {
                ensure!(!cancel.is_cancelled(), "work stopped");
                let Ok(entry) = entry else { continue };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let path = entry.path().strip_prefix(root)?;
                let Ok(contents) = text(files, path) else {
                    continue;
                };
                for (line, text) in contents
                    .lines()
                    .enumerate()
                    .filter(|(_, text)| text.contains(&query))
                {
                    matches.push(json!({"path":path,"line":line+1,"text":truncate(text,240)}));
                    if matches.len() >= 30 {
                        return Ok(json!({"matches":matches,"limit_reached":true}).to_string());
                    }
                }
            }
            Ok(json!({"matches":matches}).to_string())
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
