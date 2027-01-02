//! The operations the host offered this device. They live outside one
//! connection, so a dropped connection never runs one twice or loses a result:
//! a running operation keeps going for the grace the host allows, and its
//! result waits to be sent on the next connection.

use crate::plugins::Unfinished;
use anyhow::{Result, anyhow};
use ene_rpc::{self as w, device::GRACE, device_message::Payload};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

/// How many operations may run at once.
const MAX_RUNNING: usize = 8;
/// The most characters of a failure the host is told.
const MAX_REASON: usize = 400;

/// What this device says on its connection.
pub(super) type Outbox = mpsc::UnboundedSender<w::DeviceMessage>;

pub(super) fn message(payload: Payload) -> w::DeviceMessage {
    w::DeviceMessage {
        payload: Some(payload),
        ..Default::default()
    }
}

/// What an operation answers: what the model reads, and the one picture a call
/// may carry.
#[derive(Debug)]
pub(crate) struct Output {
    pub value: Value,
    pub frame: Option<w::ScreenFrame>,
}

impl From<Value> for Output {
    fn from(value: Value) -> Self {
        Self { value, frame: None }
    }
}

enum Entry {
    Offered(w::DeviceOperation),
    Running {
        cancel: CancellationToken,
        /// Ends with the connection, such as a gesture or input on the screen.
        immediate: bool,
    },
    /// Kept until the host has had a connection to read it on.
    Done(w::OperationResult, Instant),
}

struct Inner {
    entries: HashMap<String, Entry>,
    link: Option<Outbox>,
    /// When the link was lost last.
    lost: Instant,
}

impl Inner {
    fn send(&self, payload: Payload) {
        if let Some(link) = &self.link {
            let _closed = link.send(message(payload));
        }
    }
}

#[derive(Clone)]
pub(crate) struct Operations(Arc<Mutex<Inner>>);

impl Default for Operations {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            entries: HashMap::new(),
            link: None,
            lost: Instant::now(),
        })))
    }
}

/// Serves the operations' connection until it is dropped.
pub(super) struct Attached(Operations);

impl Drop for Attached {
    fn drop(&mut self) {
        self.0.detach();
    }
}

impl Operations {
    /// Serves a new connection: returns what this device still owns, for the
    /// hello, and queues the results the host may not have read.
    pub(super) fn attach(&self, link: Outbox) -> (Vec<String>, Attached) {
        let mut inner = self.0.lock();
        inner
            .entries
            .retain(|_, entry| !matches!(entry, Entry::Done(_, at) if at.elapsed() >= GRACE));
        inner.link = Some(link);
        let mut unfinished = Vec::new();
        for (id, entry) in &inner.entries {
            if let Entry::Done(result, _) = entry {
                inner.send(Payload::Result(Box::new(result.clone())));
            }
            unfinished.push(id.clone());
        }
        (unfinished, Attached(self.clone()))
    }

    /// The connection dropped: what is immediate stops now, an offer is
    /// forgotten (the host offers it again), and the rest keeps running unless
    /// the device stays away past the grace.
    fn detach(&self) {
        let mut inner = self.0.lock();
        inner.link = None;
        inner.lost = Instant::now();
        inner.entries.retain(|_, entry| match entry {
            Entry::Offered(_) => false,
            Entry::Running { cancel, immediate } => {
                if *immediate {
                    cancel.cancel();
                }
                !*immediate
            }
            Entry::Done(..) => true,
        });
        let operations = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(GRACE).await;
            let mut inner = operations.0.lock();
            if inner.link.is_some() || inner.lost.elapsed() < GRACE {
                return;
            }
            inner.entries.retain(|_, entry| {
                if let Entry::Running { cancel, .. } = entry {
                    cancel.cancel();
                    return false;
                }
                true
            });
        });
    }

    /// Claims a new offer; an offer seen before is answered again.
    pub(super) fn offered(&self, operation: w::DeviceOperation) {
        let mut inner = self.0.lock();
        match inner.entries.get(&operation.id) {
            None | Some(Entry::Offered(_)) => {
                let id = w::Id {
                    id: operation.id.clone(),
                    ..Default::default()
                };
                inner
                    .entries
                    .insert(operation.id.clone(), Entry::Offered(operation));
                inner.send(Payload::Claim(Box::new(id)));
            }
            Some(Entry::Done(result, _)) => inner.send(Payload::Result(Box::new(result.clone()))),
            Some(Entry::Running { .. }) => {}
        }
    }

    /// Begins a claimed operation, once. `immediate` says whether a capability
    /// ends with the connection.
    pub(super) fn start(
        &self,
        id: &str,
        immediate: impl Fn(&str) -> bool,
    ) -> Option<(w::DeviceOperation, CancellationToken)> {
        let mut inner = self.0.lock();
        let running = inner.entries.values();
        let busy = running
            .filter(|entry| matches!(entry, Entry::Running { .. }))
            .count()
            >= MAX_RUNNING;
        let entry = inner.entries.get_mut(id)?;
        let Entry::Offered(operation) = entry else {
            return None;
        };
        let operation = operation.clone();
        let cancel = CancellationToken::new();
        *entry = Entry::Running {
            cancel: cancel.clone(),
            immediate: immediate(&operation.capability),
        };
        drop(inner);
        if busy {
            self.finish(operation.id, Err(anyhow!("device is busy")));
            return None;
        }
        Some((operation, cancel))
    }

    /// Answers an operation that still runs.
    pub(super) fn finish(&self, id: String, answer: Result<Output>) {
        let mut inner = self.0.lock();
        let Some(entry @ Entry::Running { .. }) = inner.entries.get_mut(&id) else {
            return;
        };
        let result = result(id, answer);
        *entry = Entry::Done(result.clone(), Instant::now());
        inner.send(Payload::Result(Box::new(result)));
    }

    pub(super) fn cancel(&self, id: &str) {
        if let Some(Entry::Running { cancel, .. }) = self.0.lock().entries.remove(id) {
            cancel.cancel();
        }
    }
}

fn result(id: String, answer: Result<Output>) -> w::OperationResult {
    let Output { value, frame } = match answer {
        Ok(output) => output,
        Err(error) => {
            let reason: String = error.to_string().chars().take(MAX_REASON).collect();
            return w::OperationResult::incomplete(id, error.is::<Unfinished>(), &reason);
        }
    };
    let mut result_json = value.to_string();
    if result_json.len() > w::OperationResult::MAX_JSON {
        // What the operation did stands: only what it said is left out.
        let reason = "the operation ended, but its result was too large to send";
        result_json = json!({"status": "RESULT_LEFT_OUT", "reason": reason}).to_string();
    }
    w::OperationResult {
        id,
        outcome: w::Outcome::Completed.into(),
        result_json,
        frame: frame.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(id: &str, capability: &str) -> w::DeviceOperation {
        w::DeviceOperation {
            id: id.into(),
            capability: capability.into(),
            ..Default::default()
        }
    }

    fn body(capability: &str) -> bool {
        capability.starts_with("body.")
    }

    fn sent(messages: &mut mpsc::UnboundedReceiver<w::DeviceMessage>) -> Vec<String> {
        std::iter::from_fn(|| messages.try_recv().ok())
            .filter_map(|message| match message.payload? {
                Payload::Claim(id) => Some(format!("claim {}", id.id)),
                Payload::Result(result) => Some(format!("result {}", result.id)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn work_outlives_a_drop_and_its_result_reaches_the_next_connection() -> Result<()> {
        let operations = Operations::default();
        let (link, mut messages) = mpsc::unbounded_channel();
        let (unfinished, attached) = operations.attach(link);
        assert_eq!(unfinished, Vec::<String>::new());
        operations.offered(offer("read", "work.read"));
        operations.offered(offer("nod", "body.motion"));
        assert_eq!(sent(&mut messages), ["claim read", "claim nod"]);
        let (_, work) = operations.start("read", body).ok_or(anyhow!("read"))?;
        assert!(operations.start("read", body).is_none(), "it starts once");
        let (_, gesture) = operations.start("nod", body).ok_or(anyhow!("nod"))?;
        drop(attached);
        assert!(gesture.is_cancelled(), "a gesture ends with the connection");
        assert!(!work.is_cancelled(), "work keeps running through a drop");
        operations.finish("read".into(), Ok(json!({}).into()));

        let (link, mut messages) = mpsc::unbounded_channel();
        let (unfinished, _attached) = operations.attach(link);
        assert_eq!(unfinished, ["read"]);
        assert_eq!(sent(&mut messages), ["result read"]);
        // A repeated offer of finished work is answered with its result again.
        operations.offered(offer("read", "work.read"));
        assert_eq!(sent(&mut messages), ["result read"]);
        operations.offered(offer("other", "work.read"));
        let (_, other) = operations.start("other", body).ok_or(anyhow!("other"))?;
        operations.cancel("other");
        assert!(other.is_cancelled());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn work_ends_when_the_device_stays_away_and_a_full_device_refuses_more() {
        let operations = Operations::default();
        let (link, mut messages) = mpsc::unbounded_channel();
        let (_, attached) = operations.attach(link);
        let mut running = Vec::new();
        for index in 0..=MAX_RUNNING {
            let id = index.to_string();
            operations.offered(offer(&id, "work.read"));
            running.extend(operations.start(&id, body));
        }
        assert_eq!(running.len(), MAX_RUNNING);
        let last = sent(&mut messages).pop();
        assert_eq!(last, Some(format!("result {MAX_RUNNING}")));
        drop(attached);
        tokio::time::sleep(GRACE * 2).await;
        assert!(running.iter().all(|(_, cancel)| cancel.is_cancelled()));
    }

    /// The host drops a result it finds too large, and the call would wait for it
    /// until it times out.
    #[test]
    fn a_result_too_large_to_send_still_says_how_the_call_ended() {
        let text = "\"".repeat(w::OperationResult::MAX_JSON / 2);
        let ended = result("a".into(), Ok(json!({"text": text}).into()));
        assert_eq!(ended.outcome, w::Outcome::Completed);
        assert!(ended.result_json.contains("RESULT_LEFT_OUT"));
    }

    #[test]
    fn a_call_that_stopped_part_way_is_not_called_failed() {
        let uncertain = result("a".into(), Err(Unfinished.into()));
        assert_eq!(uncertain.outcome, w::Outcome::Unknown);
        let failed = result("a".into(), Err(anyhow!("{}", "長".repeat(MAX_REASON * 2))));
        assert_eq!(failed.outcome, w::Outcome::Failed);
        assert_eq!(failed.result_json.matches('長').count(), MAX_REASON);
    }
}
