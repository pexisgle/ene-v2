//! How one turn is shown and spoken: what the listener reads as the model
//! writes it, and the one utterance the whole turn is heard in.

use super::{Dialogue, new_message, plan::Plan};
use crate::{
    actor::Host,
    voice::{self, Preparing, latency::Milestone},
};
use ene_core::{
    conversation::Role,
    reply::{Piece, Reply},
    speech_guide::SpeechGuide,
};
use ene_rpc::text_delta::Change;
use std::sync::Arc;
use tokio::sync::mpsc;

/// The most deltas one batch of a reply may carry.
const BATCH: usize = 32;

/// One turn's showing and speaking. It serves the whole turn, so the head goes
/// on in the utterance the quick reply opened.
pub(super) struct Delivery<'a> {
    host: &'a Host,
    dialogue: &'a Arc<Dialogue>,
    guide: SpeechGuide,
    voice: Voice,
    /// The reply last seen, whose first words are timed.
    timed: Option<Milestone>,
}

/// What a turn sounds like: the utterance it opened, and the engine that says
/// it.
enum Voice {
    /// Nobody hears this turn: it has no voice, nobody listens, or its utterance
    /// was stopped.
    Silent,
    /// The next clause opens an utterance.
    Ready(Preparing),
    Speaking(Preparing, mpsc::UnboundedSender<String>),
}

impl<'a> Delivery<'a> {
    /// Starts preparing the companion's voice, when it has one.
    pub(super) fn new(host: &'a Host, dialogue: &'a Arc<Dialogue>, plan: &Plan) -> Self {
        let voice = plan.voice.clone();
        Self {
            host,
            dialogue,
            guide: plan.guide(),
            voice: voice.map_or(Voice::Silent, |voice| Voice::Ready(voice.prepare(host))),
            timed: None,
        }
    }

    /// Shows and says one reply as it is written, until it ends or the turn no
    /// longer owns the utterance. `first` is what its first words are timed as.
    ///
    /// Answers what the listener read of it, which is what the history keeps, or
    /// `None` when that is nothing.
    pub(super) async fn deliver(
        &mut self,
        mut deltas: mpsc::UnboundedReceiver<String>,
        first: Milestone,
    ) -> Option<String> {
        let mut reply = Reply::new(&self.guide);
        let mut shown = String::new();
        let mut batch = Vec::with_capacity(BATCH);
        while deltas.recv_many(&mut batch, BATCH).await > 0 {
            let text: String = batch.drain(..).collect();
            let Some(piece) = reply.push(&text) else {
                continue;
            };
            if !self.emit(&piece, first).await {
                break;
            }
            shown.push_str(&piece.shown);
        }
        if let Some(piece) = reply.finish()
            && self.emit(&piece, first).await
        {
            shown.push_str(&piece.shown);
        }
        let said = shown.trim();
        (!said.is_empty()).then(|| said.to_owned())
    }

    /// Takes back what the turn has shown. What was said of it goes on until what
    /// follows opens an utterance of its own.
    pub(super) async fn retract(&mut self) {
        let dialogue = self.dialogue.clone();
        let _taken = self
            .host
            .call(async move |actor| {
                if actor.is_current_turn(&dialogue) {
                    actor.show(&dialogue, Change::Cleared(Box::default()));
                }
                Ok(())
            })
            .await;
        if let Voice::Speaking(preparing, _) = &self.voice {
            self.voice = Voice::Ready(preparing.clone());
        }
    }

    /// Keeps what a remark said as a message of the turn, and clears it from what
    /// the turn shows, so what follows is read as the next thing said.
    ///
    /// The utterance goes on: what the turn says next is said in the one the
    /// remark opened. `None` keeps nothing.
    pub(super) async fn keep(&self, said: Option<String>) {
        let Some(said) = said else {
            return;
        };
        let dialogue = self.dialogue.clone();
        let journalled = self
            .host
            .call(async move |actor| {
                if !actor.is_current_turn(&dialogue) {
                    return Ok(());
                }
                let message = new_message(&dialogue.turn, Role::Assistant, said);
                actor.append_turn(&dialogue, message).await?;
                actor.show(&dialogue, Change::Cleared(Box::default()));
                Ok(())
            })
            .await;
        if let Err(error) = journalled {
            tracing::warn!(%error, "the remark was not kept");
        }
    }

    /// Shows one piece and says its clauses, in one actor call that claims the
    /// turn. Answers whether the turn still owns the utterance.
    async fn emit(&mut self, piece: &Piece, first: Milestone) -> bool {
        let shown = piece.shown.clone();
        let dialogue = self.dialogue.clone();
        let claimed = self
            .host
            .call(async move |actor| {
                let claimed = actor.claim(&dialogue).await;
                if claimed && !shown.is_empty() {
                    actor.show(&dialogue, Change::Text(shown));
                }
                Ok(claimed)
            })
            .await;
        if !matches!(claimed, Ok(true)) {
            return false;
        }
        if self.timed.replace(first) != Some(first) {
            self.dialogue.clock.reached(first);
        }
        self.say(&piece.clauses).await;
        true
    }

    /// Says the clauses of one piece, while anyone hears the turn.
    async fn say(&mut self, clauses: &[String]) {
        for clause in clauses {
            self.open(clause.chars().count()).await;
            if let Voice::Speaking(_, utterance) = &self.voice
                && utterance.send(clause.clone()).is_err()
            {
                self.voice = Voice::Silent;
            }
        }
    }

    /// Opens an utterance for its first clause, of `chars` characters, unless one
    /// is open or the turn is silent.
    async fn open(&mut self, chars: usize) {
        let Voice::Ready(preparing) = &self.voice else {
            return;
        };
        let preparing = preparing.clone();
        let speaker = preparing.clone();
        let (companion, clock) = (self.dialogue.companion.clone(), self.dialogue.clock);
        let opened = self
            .host
            .call(async move |actor| voice::open(actor, &companion, speaker, clock).await)
            .await;
        // The voice changes only here, so a quick reply dropped while its
        // utterance opens leaves the head able to open one.
        self.voice = match opened {
            Ok(Some(utterance)) => {
                clock.reached(Milestone::ClauseQueued { chars });
                Voice::Speaking(preparing, utterance)
            }
            Ok(None) => Voice::Silent,
            Err(error) => {
                tracing::debug!(%error, "the turn could not speak");
                Voice::Silent
            }
        };
    }
}
