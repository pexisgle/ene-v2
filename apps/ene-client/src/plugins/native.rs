//! Native extensions run in an extension process: the desktop binary started
//! with `--native-extension <library>`, which loads the library and answers
//! JSON lines on its standard streams. A crash ends that process, fails its
//! pending calls and leaves the desktop running; the next call starts it again.
//!
//! Requests are `{"id", "name", "args"}`; answers are `{"id", "result"}` or
//! `{"id", "error"}`, and events `{"event", "data"}`.
use super::{Processes, js::Message};
use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::OsString,
    io::{BufRead as _, Write as _},
    path::Path,
    process::Stdio,
    sync::Mutex,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::mpsc,
};

pub(crate) const FLAG: &str = "--native-extension";

/// The extension process's whole life: load the library, then answer calls.
pub(crate) fn serve(library: &Path) -> Result<()> {
    let output = std::sync::Arc::new(Mutex::new(std::io::stdout()));
    let events = output.clone();
    let extension = ene_platform_os::extension::Extension::load(
        library,
        Box::new(move |event, data| {
            let line = json!({"event": event, "data": parse(data)});
            if let Ok(mut out) = events.lock() {
                let _closed = writeln!(out, "{line}").and_then(|()| out.flush());
            }
        }),
    )?;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let id = request["id"].clone();
        let name = request["name"].as_str().unwrap_or_default();
        let reply = match extension.call(name, &request["args"].to_string()) {
            Ok(text) => json!({"id": id, "result": parse(&text)}),
            Err(message) => json!({"id": id, "error": message}),
        };
        let mut out = output
            .lock()
            .map_err(|_| anyhow::anyhow!("output lock poisoned"))?;
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    drop(extension);
    Ok(())
}

/// JSON from the extension; text that is not JSON is passed on as a string.
fn parse(text: &str) -> Value {
    if text.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

pub(super) struct Request {
    pub id: u64,
    pub name: String,
    pub args: Value,
}

struct Process {
    _child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Process {
    fn start(command: &[OsString], processes: &Processes) -> Result<Self> {
        let (program, args) = command.split_first().context("no extension command")?;
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(pid) = child.id() {
            processes.add(pid);
        }
        let input = child.stdin.take().context("no extension input")?;
        let output = child.stdout.take().context("no extension output")?;
        Ok(Self {
            _child: child,
            input,
            lines: BufReader::new(output).lines(),
        })
    }
}

/// The command that starts the extension process for `library`.
pub(super) fn command(library: &Path) -> Result<Vec<OsString>> {
    Ok(vec![
        std::env::current_exe()?.into_os_string(),
        FLAG.into(),
        library.as_os_str().to_owned(),
    ])
}

/// Relays a plugin's `ene.native` calls to its extension process and the
/// answers and events back to the plugin's thread.
pub(super) fn bridge(
    command: Vec<OsString>,
    inbox: std::sync::mpsc::Sender<Message>,
    processes: Processes,
) -> mpsc::UnboundedSender<Request> {
    let (send, mut requests) = mpsc::unbounded_channel::<Request>();
    tokio::spawn(async move {
        let mut process: Option<Process> = None;
        let mut pending = HashSet::new();
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { return };
                    let sent = send_request(&mut process, &command, &processes, &request).await;
                    match sent {
                        Ok(()) => { pending.insert(request.id); }
                        Err(error) => {
                            process = None;
                            let _stopped = inbox.send(Message::NativeReply {
                                id: request.id,
                                result: Err(error.to_string()),
                            });
                        }
                    }
                }
                line = next_line(&mut process) => {
                    match line {
                        Some(line) => route(&line, &mut pending, &inbox),
                        None => {
                            tracing::warn!("a native extension stopped; it restarts on the next call");
                            process = None;
                            for id in pending.drain() {
                                let _stopped = inbox.send(Message::NativeReply {
                                    id,
                                    result: Err("the native extension stopped".into()),
                                });
                            }
                        }
                    }
                }
            }
        }
    });
    send
}

async fn send_request(
    process: &mut Option<Process>,
    command: &[OsString],
    processes: &Processes,
    request: &Request,
) -> Result<()> {
    if process.is_none() {
        *process = Some(Process::start(command, processes)?);
    }
    let running = process.as_mut().context("no extension process")?;
    let line = json!({"id": request.id, "name": request.name, "args": request.args});
    running
        .input
        .write_all(format!("{line}\n").as_bytes())
        .await?;
    running.input.flush().await?;
    Ok(())
}

/// The next line from the running process; `None` when it ended. Waits
/// forever while no process runs.
async fn next_line(process: &mut Option<Process>) -> Option<String> {
    match process {
        Some(running) => running.lines.next_line().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

fn route(line: &str, pending: &mut HashSet<u64>, inbox: &std::sync::mpsc::Sender<Message>) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if let Some(event) = message["event"].as_str() {
        let _stopped = inbox.send(Message::Event {
            name: format!("native:{event}"),
            data: message["data"].clone(),
        });
    } else if let Some(id) = message["id"].as_u64()
        && pending.remove(&id)
    {
        let result = match message["error"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(message["result"].clone()),
        };
        let _stopped = inbox.send(Message::NativeReply { id, result });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A stand-in extension process: it answers the first call, sends an
    /// event, then exits as if it crashed.
    const FAKE: &str = r#"read line
echo '{"event":"tick","data":{"n":1}}'
echo '{"id":1,"result":{"pong":true}}'
read line
exit 3"#;

    fn receive(inbox: &std::sync::mpsc::Receiver<Message>) -> Result<Message> {
        Ok(inbox.recv_timeout(Duration::from_secs(5))?)
    }

    #[tokio::test]
    async fn calls_events_and_a_crash_reach_the_plugin_thread() -> Result<()> {
        let (send, inbox) = std::sync::mpsc::channel();
        let native = bridge(
            vec!["sh".into(), "-c".into(), FAKE.into()],
            send,
            Processes::default(),
        );
        let request = |id| Request {
            id,
            name: "ping".into(),
            args: json!({}),
        };
        native.send(request(1)).ok().context("bridge")?;
        let inbox = tokio::task::spawn_blocking(move || -> Result<_> {
            assert!(
                matches!(receive(&inbox)?, Message::Event { ref name, .. } if name == "native:tick")
            );
            assert!(matches!(
                receive(&inbox)?,
                Message::NativeReply { id: 1, result: Ok(ref value) } if value["pong"] == true
            ));
            Ok(inbox)
        })
        .await??;
        native.send(request(2)).ok().context("bridge")?;
        let reply = tokio::task::spawn_blocking(move || receive(&inbox)).await??;
        assert!(matches!(
            reply,
            Message::NativeReply {
                id: 2,
                result: Err(_)
            }
        ));
        Ok(())
    }
}
