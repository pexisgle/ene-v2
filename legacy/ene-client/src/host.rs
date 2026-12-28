//! What this desktop knows of its host, and the one way to ask it something.
//!
//! The host says everything once and this keeps it: a window reads it here and
//! draws itself again when it changes.

mod conversations;

use crate::network::{Clients, Update, explain, explained};
use anyhow::Result;
pub(crate) use conversations::{Conversation, Conversations, Earlier};
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use futures_util::future::BoxFuture;
use gpui::{Context, EventEmitter, SharedString};

pub(crate) struct Host {
    /// Who this device is to the host.
    pub device: String,
    /// The host's services, while it is connected.
    clients: Option<Clients>,
    pub ever_connected: bool,
    /// Whether this desktop can tell which window is in front.
    pub sees: bool,
    pub snapshot: w::Snapshot,
    pub settings: w::Settings,
    pub conversations: Conversations,
}

/// What the host answers, or why it did not in the person's words.
pub(crate) type Answer<T> = BoxFuture<'static, Result<T, SharedString>>;

/// Something that happened, which no later look at the state would show.
pub(crate) enum Told {
    /// Something the person should know, of one companion or of the desktop.
    Notice {
        companion: Option<String>,
        text: SharedString,
    },
    /// The words of a message that was never answered, free to be sent again.
    Retracted { companion: String, text: String },
}

impl EventEmitter<Told> for Host {}

impl Host {
    pub(crate) fn new(device: String) -> Self {
        Self {
            device,
            clients: None,
            ever_connected: false,
            sees: false,
            snapshot: w::Snapshot::default(),
            settings: w::Settings::default(),
            conversations: Conversations::default(),
        }
    }

    pub(crate) fn connected(&self) -> bool {
        self.clients.is_some()
    }

    pub(crate) fn companion(&self, id: &str) -> Option<&w::Companion> {
        self.snapshot.companions.iter().find(|item| item.id == id)
    }

    /// The companions on this device.
    pub(crate) fn here(&self) -> impl Iterator<Item = &w::Companion> {
        crate::network::living_on(&self.snapshot, &self.device)
    }

    /// The model that serves `role` for a companion: its own, or the one every
    /// companion uses.
    pub(crate) fn serving<'a>(
        &'a self,
        companion: &'a w::Companion,
        role: Role,
    ) -> Option<&'a w::ModelSelection> {
        role.serving(&companion.models, &self.settings.assignments.models)
    }

    /// Asks the host something, and carries on asking if nobody waits for the
    /// answer.
    pub(crate) fn ask<T, F>(&self, question: impl FnOnce(Clients) -> F) -> Answer<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let asked = self
            .clients
            .clone()
            .map(|clients| tokio::spawn(question(clients)));
        Box::pin(async move {
            let asked = asked.ok_or("ホストにつながっていません。")?;
            let answer = asked.await.map_err(anyhow::Error::from).flatten();
            answer.map_err(|error| explained(&error).into())
        })
    }

    /// Reads the messages of `companion` before the ones that are here, unless
    /// they are being read already.
    pub(crate) fn read_earlier(&mut self, companion: &str, cx: &mut Context<Self>) {
        let Some(before) = self.conversations.reading(companion) else {
            return;
        };
        let companion = companion.to_owned();
        let request = w::HistoryRequest {
            companion_id: companion.clone(),
            before,
            ..Default::default()
        };
        let page = self
            .ask(async move |clients| Ok(clients.chat.get_history(request).await?.into_owned()));
        cx.spawn(async move |host, cx| {
            let page = page.await;
            let _closed = host.update(cx, |host, cx| {
                if let Err(text) = &page {
                    let text = text.clone();
                    let companion = Some(companion.clone());
                    cx.emit(Told::Notice { companion, text });
                }
                host.conversations.read(&companion, before, page.ok());
                cx.notify();
            });
        })
        .detach();
    }

    /// Takes in what the connection reports.
    pub(crate) fn apply(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Connected { clients, sees } => {
                self.clients = Some(*clients);
                self.ever_connected = true;
                self.sees = sees;
            }
            Update::Disconnected => {
                self.clients = None;
                // The next connection starts from its own snapshot.
                self.conversations = Conversations::default();
            }
            Update::Notice(text) => cx.emit(Told::Notice {
                companion: None,
                text: text.into(),
            }),
            Update::Event(event) => self.happened(event, cx),
        }
        cx.notify();
    }

    fn happened(&mut self, event: w::Event, cx: &mut Context<Self>) {
        match event.payload {
            Some(Payload::Snapshot(snapshot)) => {
                self.conversations.resume(&snapshot);
                self.snapshot = *snapshot;
            }
            Some(Payload::Settings(settings)) => self.settings = *settings,
            Some(Payload::Message(message)) => self.conversations.said(*message),
            Some(Payload::Delta(delta)) => self.conversations.streamed(&delta),
            Some(Payload::Turn(turn)) => self.turn(&turn, cx),
            Some(Payload::HistoryErased(_)) => self.conversations = Conversations::default(),
            Some(Payload::Approval(approval)) => {
                let approvals = &mut self.snapshot.approvals;
                approvals.retain(|existing| existing.id != approval.id);
                approvals.push(*approval);
            }
            Some(Payload::WorkStalled(work)) => cx.emit(Told::Notice {
                companion: Some(work.companion_id),
                text: "作業が2分以上進んでいません。".into(),
            }),
            _ => {}
        }
    }

    fn turn(&mut self, turn: &w::TurnState, cx: &mut Context<Self>) {
        self.conversations.turn(turn);
        let Some(failure) = turn.failure.as_option() else {
            return;
        };
        if let Some(reason) = failure.reason {
            let text = match reason.as_known().unwrap_or_default() {
                w::ErrorReason::Unspecified => "応答を生成できませんでした。",
                reason => explain(reason),
            };
            cx.emit(Told::Notice {
                companion: Some(turn.companion_id.clone()),
                text: text.into(),
            });
        }
        // A message this desktop never showed has nothing to give back.
        if let Some(text) = &failure.retracted_text
            && self.conversations.retract(turn)
        {
            cx.emit(Told::Retracted {
                companion: turn.companion_id.clone(),
                text: text.clone(),
            });
        }
    }
}
