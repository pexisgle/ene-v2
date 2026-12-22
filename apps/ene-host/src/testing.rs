//! What the host's tests share: an actor to act on directly, and a running host
//! with a person at its cards.

use crate::{
    actor::{Actor, Host},
    approval::Operation,
};
use anyhow::Result;
use ene_rpc::{self as w, approval_answer::Choice, event::Payload};
use std::{
    ops::{Deref, DerefMut},
    path::Path,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{sync::broadcast, task::JoinHandle};

/// An actor nothing runs: a test calls what an actor turn would, and what that
/// spawns finds the host stopped.
pub(crate) struct TestActor {
    actor: Actor,
    state: TempDir,
}

impl TestActor {
    pub(crate) async fn new() -> Result<Self> {
        Self::on(tempfile::tempdir()?).await
    }

    async fn on(state: TempDir) -> Result<Self> {
        crate::keyring::use_session_store();
        let seeds = crate::character::bundled::repository();
        let (actor, _jobs) = Actor::open(state.path().to_owned(), seeds).await?;
        Ok(Self { actor, state })
    }

    /// The actor the next start reads from the same state.
    pub(crate) async fn restart(self) -> Result<Self> {
        self.actor.db.close().await;
        Self::on(self.state).await
    }
}

impl Deref for TestActor {
    type Target = Actor;

    fn deref(&self) -> &Actor {
        &self.actor
    }
}

impl DerefMut for TestActor {
    fn deref_mut(&mut self) -> &mut Actor {
        &mut self.actor
    }
}

/// A running host, and what it published since it started.
pub(crate) struct TestHost {
    pub host: Host,
    pub events: broadcast::Receiver<w::Event>,
    state: TempDir,
    running: JoinHandle<()>,
}

impl TestHost {
    pub(crate) async fn new() -> Result<Self> {
        Self::on(tempfile::tempdir()?).await
    }

    /// A host on a state the test prepared.
    pub(crate) async fn on(state: TempDir) -> Result<Self> {
        crate::keyring::use_session_store();
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let events = host
            .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
            .await?;
        Ok(Self {
            host,
            events,
            state,
            running,
        })
    }

    pub(crate) fn state(&self) -> &Path {
        self.state.path()
    }

    pub(crate) async fn stop(self) -> Result<TempDir> {
        self.host.shutdown.cancel();
        self.running.await?;
        Ok(self.state)
    }

    /// The next card a call raises.
    pub(crate) async fn next_card(&mut self) -> Result<w::Approval> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Payload::Approval(card)) = self.events.recv().await?.payload {
                    return Ok(*card);
                }
            }
        })
        .await?
    }

    /// The cards raised since the last look, without waiting for one.
    pub(crate) fn cards(&mut self) -> Vec<w::Approval> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter_map(|event| match event.payload? {
                Payload::Approval(card) => Some(*card),
                _ => None,
            })
            .collect()
    }

    pub(crate) async fn answer(&self, card: &w::Approval, choice: Choice) -> Result<()> {
        let answer = w::ApprovalAnswer {
            id: card.id.clone(),
            choice: choice.into(),
            ..Default::default()
        };
        self.call(move |actor| Box::pin(crate::approval::answer(actor, answer)))
            .await?;
        Ok(())
    }

    /// Saves a rule for every receiver of `operation`.
    pub(crate) async fn rule(&self, effect: w::RuleEffect, operation: &str) -> Result<()> {
        let rule = w::Rule {
            operation: operation.into(),
            effect: effect.into(),
            ..Default::default()
        };
        self.call(move |actor| Box::pin(async move { actor.put_rule(rule).await }))
            .await?;
        Ok(())
    }
}

impl Deref for TestHost {
    type Target = Host;

    fn deref(&self) -> &Host {
        &self.host
    }
}

/// A call of `ene` in `run`, which is empty outside one.
pub(crate) fn operation(host: &Host, run: &str) -> Operation {
    Operation {
        companion: "ene".into(),
        run: run.into(),
        brief: String::new(),
        cancel: host.shutdown.child_token(),
    }
}
