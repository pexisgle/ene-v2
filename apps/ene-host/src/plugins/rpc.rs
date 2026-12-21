//! JSON-RPC 2.0 over a child's standard input and output, one message per
//! line, as MCP's stdio transport does.
//!
//! A notification that belongs to a call names it in `params.request`, so
//! `generate/delta` and audio chunks reach the call that asked for them.
use anyhow::{Context as _, Result, anyhow, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::{
    codec::{FramedRead, FramedWrite, LinesCodec},
    sync::CancellationToken,
};

/// The largest message either side may send; audio travels as base64.
const MAX_LINE: usize = 32 * 1024 * 1024;

type Writer = FramedWrite<tokio::process::ChildStdin, LinesCodec>;

struct Call {
    reply: oneshot::Sender<Result<Value>>,
    notifications: Option<mpsc::Sender<(String, Value)>>,
}

/// A running plugin process. Dropping the last handle stops it.
#[derive(Clone)]
pub(crate) struct Peer(Arc<Inner>);

struct Inner {
    writer: tokio::sync::Mutex<Writer>,
    calls: Mutex<HashMap<u64, Call>>,
    next: AtomicU64,
    closed: CancellationToken,
    _child: crate::process::Child,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

impl Peer {
    pub(crate) fn spawn(
        program: &str,
        args: &[String],
        dir: &Path,
        env: &[(String, String)],
    ) -> Result<Self> {
        let (child, input, output) = crate::process::spawn_with(program, args, Some(dir), env)?;
        let inner = Arc::new(Inner {
            writer: tokio::sync::Mutex::new(FramedWrite::new(
                input,
                LinesCodec::new_with_max_length(MAX_LINE),
            )),
            calls: Mutex::default(),
            next: AtomicU64::new(1),
            closed: CancellationToken::new(),
            _child: child,
        });
        let reader = Arc::downgrade(&inner);
        let closed = inner.closed.clone();
        tokio::spawn(async move {
            let mut lines = FramedRead::new(output, LinesCodec::new_with_max_length(MAX_LINE));
            loop {
                let line = tokio::select! {
                    () = closed.cancelled() => break,
                    line = lines.next() => line,
                };
                let Some(Ok(line)) = line else { break };
                let Some(inner) = reader.upgrade() else { break };
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    inner.receive(message).await;
                }
            }
            if let Some(inner) = reader.upgrade() {
                inner.closed.cancel();
                for (_, call) in inner.calls.lock().drain() {
                    let _gone = call.reply.send(Err(anyhow!("the plugin process exited")));
                }
            }
        });
        Ok(Self(inner))
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.0.closed.is_cancelled()
    }

    /// Calls `method` and waits for its result, passing the call's
    /// notifications to `notifications` as they arrive.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        notifications: Option<mpsc::Sender<(String, Value)>>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let (_, answer) = self
            .start_call(method, params, notifications, timeout, cancel.clone())
            .await?;
        answer.await
    }

    /// Sends `method` and answers the call's id with the future that waits for
    /// its result.
    ///
    /// A call that stays open for as long as a session lasts - speech that
    /// takes text clause by clause - needs its id before the child answers, so
    /// the request is written here and the answer is left to the caller. The
    /// answer borrows nothing from this peer, so it can be waited on anywhere.
    pub(crate) async fn start_call(
        &self,
        method: &str,
        params: Value,
        notifications: Option<mpsc::Sender<(String, Value)>>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(u64, impl Future<Output = Result<Value>> + use<>)> {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        self.0.calls.lock().insert(
            id,
            Call {
                reply,
                notifications,
            },
        );
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.0.send(&message).await {
            self.0.calls.lock().remove(&id);
            return Err(error);
        }
        let peer = self.clone();
        let answer = async move {
            let outcome = tokio::select! {
                () = cancel.cancelled() => Err(anyhow!("plugin call cancelled")),
                () = peer.0.closed.cancelled() => Err(anyhow!("the plugin process exited")),
                result = tokio::time::timeout(timeout, answer) => match result {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err(anyhow!("the plugin process exited")),
                    Err(_) => Err(anyhow!("the plugin did not answer in time")),
                },
            };
            if outcome.is_err() && peer.0.calls.lock().remove(&id).is_some() && !peer.is_closed() {
                let _ignored = peer
                    .0
                    .send(&json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}}))
                    .await;
            }
            outcome
        };
        Ok((id, answer))
    }

    /// Sends `method` as a notification: a message no child answers.
    ///
    /// A notification belongs to a call through its own `params.request`, which
    /// is what lets a child route a session's text to the request it opened.
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<()> {
        if self.is_closed() {
            bail!("the plugin process exited");
        }
        self.0
            .send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }
}

impl Inner {
    async fn send(&self, message: &Value) -> Result<()> {
        self.writer
            .lock()
            .await
            .send(message.to_string())
            .await
            .context("the plugin process is not reading")
    }

    async fn receive(&self, message: Value) {
        let id = message.get("id").and_then(Value::as_u64);
        match (message.get("method").and_then(Value::as_str), id) {
            (Some(_), Some(_)) => {
                // The host offers no methods to plugins yet.
                let _ignored = self
                    .send(&json!({"jsonrpc": "2.0", "id": message["id"],
                        "error": {"code": -32601, "message": "method not found"}}))
                    .await;
            }
            (Some(method), None) => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let Some(request) = params.get("request").and_then(Value::as_u64) else {
                    return;
                };
                let sender = self
                    .calls
                    .lock()
                    .get(&request)
                    .and_then(|call| call.notifications.clone());
                if let Some(sender) = sender {
                    let _closed = sender.send((method.to_owned(), params)).await;
                }
            }
            (None, Some(id)) => {
                let Some(call) = self.calls.lock().remove(&id) else {
                    return;
                };
                let result = match message.get("error") {
                    Some(error) => Err(anyhow!(
                        "plugin error: {}",
                        error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .chars()
                            .take(300)
                            .collect::<String>()
                    )),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _gone = call.reply.send(result);
            }
            (None, None) => {}
        }
    }
}

/// Reads `result` as `T`, naming the method when the plugin answered wrongly.
pub(crate) fn decode<T: serde::de::DeserializeOwned>(method: &str, value: Value) -> Result<T> {
    match serde_json::from_value(value) {
        Ok(value) => Ok(value),
        Err(_) => bail!("the plugin answered {method} in an unexpected shape"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn calls_get_their_own_results_and_notifications() -> Result<()> {
        let script = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{"jsonrpc":"2.0","method":"generate/delta","params":{"request":%s,"text":"hi"}}\n' "$id"
  printf '{"jsonrpc":"2.0","id":%s,"result":{"echo":%s}}\n' "$id" "$id"
done"#;
        let dir = tempfile::tempdir()?;
        let peer = Peer::spawn("sh", &["-c".into(), script.into()], dir.path(), &[])?;
        let (send, mut notes) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let first = peer
            .call(
                "generate",
                json!({}),
                Some(send),
                Duration::from_secs(5),
                &cancel,
            )
            .await?;
        assert_eq!(first, json!({"echo": 1}));
        let (method, params) = notes.recv().await.context("no delta")?;
        assert_eq!(
            (method.as_str(), &params["text"]),
            ("generate/delta", &json!("hi"))
        );
        let second = peer
            .call("generate", json!({}), None, Duration::from_secs(5), &cancel)
            .await?;
        assert_eq!(second, json!({"echo": 2}));
        Ok(())
    }

    #[tokio::test]
    async fn a_process_that_exits_fails_its_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let peer = Peer::spawn("sh", &["-c".into(), "read line".into()], dir.path(), &[])?;
        let error = peer
            .call(
                "models/list",
                json!({}),
                None,
                Duration::from_secs(5),
                &CancellationToken::new(),
            )
            .await;
        assert!(error.is_err());
        Ok(())
    }
}

/// The tests a scripted child runs on both Windows and Linux: a plugin process
/// is the same protocol everywhere, so these do not hide behind a shell.
#[cfg(test)]
mod session_tests {
    use super::*;

    /// The interpreter this platform provides, or `None` when the machine has
    /// no Python for a fake plugin child.
    fn python() -> Option<&'static str> {
        let program = if cfg!(windows) { "python" } else { "python3" };
        let ready = std::process::Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        ready.then_some(program)
    }

    /// A child that prints each message it sends on a line of its own, as the
    /// protocol asks.
    fn spawn(program: &str, script: &str, dir: &Path, extra: &[String]) -> Result<Peer> {
        let mut args = vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()];
        args.extend_from_slice(extra);
        Peer::spawn(program, &args, dir, &[])
    }

    #[tokio::test]
    async fn an_open_call_learns_its_id_and_answers_after_the_notifications() -> Result<()> {
        let Some(python) = python() else {
            eprintln!("skipped: no Python interpreter for a scripted plugin child");
            return Ok(());
        };
        // A session child: it remembers the id of the request it opened, sends
        // one audio notification per clause, and answers only once the host
        // ends the utterance.
        let script = r#"import json, sys
opened = None
for line in sys.stdin:
    message = json.loads(line)
    name = message.get("method")
    if name == "synthesize/open":
        opened = message["id"]
    elif name == "synthesize/text":
        print(json.dumps({"jsonrpc": "2.0", "method": "synthesize/audio",
            "params": {"request": opened, "pcm": "AQACAA==", "rate": 24000}}), flush=True)
    elif name == "synthesize/end":
        print(json.dumps({"jsonrpc": "2.0", "id": opened, "result": {}}), flush=True)
"#;
        let dir = tempfile::tempdir()?;
        let peer = spawn(python, script, dir.path(), &[])?;
        let (send, mut notes) = mpsc::channel(4);
        let (id, answer) = peer
            .start_call(
                "synthesize/open",
                json!({}),
                Some(send),
                Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(id, 1, "a fresh process answers its first request with id 1");
        peer.notify(
            "synthesize/text",
            json!({"request": id, "text": "こんにちは"}),
        )
        .await?;
        let (method, params) = notes.recv().await.context("no audio")?;
        assert_eq!(method, "synthesize/audio");
        assert_eq!(
            (params["request"].as_u64(), &params["pcm"]),
            (Some(id), &json!("AQACAA==")),
            "the audio names the request it answers: {params}"
        );
        // The request stays open until the utterance ends.
        tokio::pin!(answer);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut answer)
                .await
                .is_err(),
            "the open request answered before the utterance ended"
        );
        peer.notify("synthesize/end", json!({"request": id}))
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(10), answer).await??;
        assert_eq!(result, json!({}));
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_call_asks_the_child_to_stop() -> Result<()> {
        let Some(python) = python() else {
            eprintln!("skipped: no Python interpreter for a scripted plugin child");
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("seen");
        // The child records every line it reads, and answers none of them.
        let script = r#"import sys
log = open(sys.argv[1], "a")
for line in sys.stdin:
    log.write(line)
    log.flush()
"#;
        let peer = spawn(
            python,
            script,
            dir.path(),
            &[log.to_string_lossy().into_owned()],
        )?;
        let cancel = CancellationToken::new();
        let (_, answer) = peer
            .start_call(
                "synthesize/open",
                json!({}),
                None,
                Duration::from_secs(30),
                cancel.clone(),
            )
            .await?;
        cancel.cancel();
        assert!(answer.await.is_err(), "a cancelled call answers an error");
        let seen = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                if text.contains("$/cancelRequest") {
                    return text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the child was never asked to cancel the call")?;
        assert!(seen.contains("synthesize/open"), "{seen}");
        Ok(())
    }
}
