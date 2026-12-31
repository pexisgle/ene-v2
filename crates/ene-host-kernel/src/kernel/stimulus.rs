//! The stimuli: accepting what reaches the kernel, choosing the one companion
//! that answers it, holding back what the person asked not to hear, and the
//! words every other part reads a stimulus by.

use super::{GESTURE_ONLY, HOST_CLIENT, Kernel, PROACTIVE, companions::refresh_blobs};
use crate::{
    clock::now_iso8601,
    dialogue::TurnPlan,
    error::{KernelError, KernelResult},
    plugins::OnStimulusOutcome,
    prompt,
    resident::{Order, StopTarget},
    state,
};
use ene_domain::{
    id::{ClientId, CompanionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{Attachment, Stimulus, StimulusKind},
    types::{SpeakerKind, Urgency},
};
use ene_store::{
    inbox::NewInboxItem,
    timeline::{NewMessage, StoredMessage},
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

impl Kernel {
    /// Accepts one stimulus, records the person's words and starts the turns that
    /// answer it. Answers whether a companion took it up.
    ///
    /// Only `user.text` is the person speaking, and its stimulus id is their
    /// utterance, so a resend is answered once even after a restart. Nothing else
    /// enters the history as their words. The images travel as its `blob_ids`.
    pub async fn submit_stimulus(
        &self,
        client_id: &ClientId,
        mut stimulus: Stimulus,
    ) -> KernelResult<bool> {
        state::check_urgency(&stimulus)?;
        // Held while this one is accepted, so the same message sent twice at once
        // is still saved once.
        let accepting = self.inner.accepting.lock().await;
        if stimulus.kind == StimulusKind::UserText
            && self
                .inner
                .store
                .has_user_utterance(&UtteranceId::from(stimulus.id.clone()))
                .await?
        {
            return Ok(true);
        }
        let targets = self.targets(client_id, &stimulus).await?;
        // A companion no loop holds is refused before the words are saved.
        if let Some(missing) = targets
            .iter()
            .find(|companion_id| !self.inner.loops.lock().contains_key(companion_id))
        {
            return Err(KernelError::not_found(format!("companion {missing}")));
        }
        // The hooks read the companion a stimulus is for, so the choice is fixed
        // here, before any hook sees it.
        stimulus.target_companion_id = targets.first().cloned();
        let person = stimulus.kind == StimulusKind::UserText;
        // What the person says is numbered after the reply it cut off: every loop
        // settles its turn before the words are saved. No lock is held while
        // waiting for a loop, and no wait holds a loop.
        let mut yielded = Vec::new();
        if person {
            for companion_id in &targets {
                let (settled, settles) = oneshot::channel();
                let (words, waits_for_words) = oneshot::channel();
                if self.send_order(
                    companion_id,
                    Order::Yield {
                        settled,
                        words: waits_for_words,
                    },
                ) {
                    yielded.push((companion_id.clone(), words, settles));
                }
            }
            for (_, _, settles) in &mut yielded {
                settles.await.ok();
            }
        }
        let said = if person {
            Some(Arc::new(
                self.save_user_words(client_id, &stimulus, &targets).await?,
            ))
        } else {
            None
        };
        drop(accepting);
        // The person asked for silence: what the host raises on its own is
        // dropped before any hook hears it, or kept for a later turn.
        if !person {
            let Some(target) = targets.first() else {
                return Ok(false);
            };
            if !self.apply_quiet(target, &mut stimulus).await {
                return Ok(false);
            }
        }
        let takes_words = !yielded.is_empty();
        let cancel = CancellationToken::new();
        if self
            .inner
            .plugins
            .run_on_stimulus(&mut stimulus, &cancel, false)
            .await
            == OnStimulusOutcome::Drop
        {
            // The loops waiting for these words are let go by dropping their
            // plans, and go on as if nothing had been said.
            return Ok(false);
        }
        if person {
            // Every plan is built before any is handed over: once the words are
            // dropped here, the plan one loop runs is the last owner of them, so
            // a failed turn can still take them back.
            let plans: Vec<(oneshot::Sender<TurnPlan>, TurnPlan)> = yielded
                .into_iter()
                .map(|(companion_id, words, _)| {
                    let mut plan = TurnPlan::from_stimulus(
                        companion_id,
                        client_id.clone(),
                        UtteranceId::from(stimulus.id.clone()),
                        &stimulus,
                    );
                    plan.said = said.clone();
                    (words, plan)
                })
                .collect();
            drop(said);
            for (words, plan) in plans {
                words.send(plan).ok();
            }
            return Ok(takes_words);
        }
        self.offer_news(client_id, &stimulus, targets).await
    }

    /// The same, for a stimulus that is not the person's own words: offered to
    /// the loop when it must not wait, and written into the inbox when it may.
    async fn offer_news(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
        targets: Vec<CompanionId>,
    ) -> KernelResult<bool> {
        let mut taken = false;
        for companion_id in targets {
            taken |= self.offer(&companion_id, client_id, stimulus).await?;
        }
        Ok(taken)
    }

    /// Offers one stimulus to one companion's loop, or writes it into the inbox
    /// that loop reads when it may wait, and answers whether it was taken.
    async fn offer(
        &self,
        companion_id: &CompanionId,
        client_id: &ClientId,
        stimulus: &Stimulus,
    ) -> KernelResult<bool> {
        if stimulus.urgency == Urgency::Queue {
            self.enqueue_stimulus(companion_id, stimulus).await?;
            return Ok(self.send_order(companion_id, Order::Inbox));
        }
        let plan = TurnPlan::from_stimulus(
            companion_id.clone(),
            client_id.clone(),
            UtteranceId::new_uuid(),
            stimulus,
        );
        let (accepted, answer) = oneshot::channel();
        if !self.send_order(
            companion_id,
            Order::Stimulus {
                plan,
                urgency: stimulus.urgency,
                accepted,
            },
        ) {
            return Ok(false);
        }
        Ok(matches!(answer.await, Ok(true)))
    }

    /// Whether one plugin may raise stimuli: it is loaded, the person left it
    /// on, it answers, and it declared `stimulus_sources`.
    pub fn declares_stimulus_sources(&self, plugin_id: &PluginId) -> bool {
        self.inner.plugins.declares_stimulus_sources(plugin_id)
    }

    /// Holds back what the person asked not to hear, and answers whether the
    /// stimulus may still go on to the hooks: only noise the host makes on its
    /// own is held back
    /// ([core-concepts](docs/design/core-concepts.md) 3).
    async fn apply_quiet(&self, companion_id: &CompanionId, stimulus: &mut Stimulus) -> bool {
        if !self.inner.is_quiet(companion_id).await {
            return true;
        }
        match stimulus.kind {
            StimulusKind::PresenceObservation
            | StimulusKind::NodeEvent
            | StimulusKind::TimeIdle => {
                tracing::info!(
                    companion = %companion_id,
                    kind = ?stimulus.kind,
                    "a stimulus was dropped because the person asked for quiet"
                );
                false
            }
            // A schedule the companion set for itself is news, not a reason to
            // talk over the silence: the next turn carries it instead.
            StimulusKind::ScheduleDue if flag(stimulus, PROACTIVE) => {
                stimulus.urgency = Urgency::Background;
                true
            }
            _ => true,
        }
    }

    /// Accepts one stimulus a plugin raised: the `on_stimulus` chain hears it
    /// first, then the one companion it is for takes it.
    ///
    /// One stimulus is answered by one companion, never by every companion at
    /// once. A switch that fires while the person is away arrives as the host's
    /// own notice and is kept in the inbox for the next turn.
    pub(crate) async fn emit_plugin_stimulus(
        &self,
        plugin_id: &PluginId,
        mut stimulus: Stimulus,
    ) -> KernelResult<()> {
        state::check_urgency(&stimulus)?;
        let target = self.stimulus_target(&stimulus)?;
        // The hooks read the companion the stimulus is for, so the one chosen is
        // written on it before the chain runs.
        stimulus.target_companion_id = Some(target.clone());
        // The person asked for silence: noise the host raises on its own is
        // dropped before any hook hears it, and the companion's own proactive
        // schedule is kept as a background note for the next turn instead of
        // waking one now.
        if !self.apply_quiet(&target, &mut stimulus).await {
            tracing::info!(
                plugin = %plugin_id,
                kind = ?stimulus.kind,
                "a plugin's stimulus was dropped because the person asked for quiet"
            );
            return Ok(());
        }
        let cancel = CancellationToken::new();
        if self
            .inner
            .plugins
            .run_on_stimulus(&mut stimulus, &cancel, false)
            .await
            == OnStimulusOutcome::Drop
        {
            tracing::info!(
                plugin = %plugin_id,
                kind = ?stimulus.kind,
                "a hook dropped the stimulus a plugin raised"
            );
            return Ok(());
        }
        // Nothing lands in a conversation being erased: a plugin that raises one
        // from a hook such an erasure runs is refused at once, rather than timing
        // out into a partial erase.
        let _guard = self.inner.accepting.try_lock().map_err(|_| {
            KernelError::unavailable(
                "cannot emit a stimulus while conversation data is being erased",
            )
        })?;
        self.deliver_stimulus(&target, &stimulus).await
    }

    /// Which single companion takes one stimulus a plugin raised: the one it
    /// named, or — when it named none — the one the person is with, or else the
    /// first companion that has a loop.
    fn stimulus_target(&self, stimulus: &Stimulus) -> KernelResult<CompanionId> {
        let known = self.companions();
        if let Some(target) = &stimulus.target_companion_id {
            if !known.contains(target) {
                return Err(KernelError::not_found(format!("companion {target}")));
            }
            return Ok(target.clone());
        }
        let present = self.inner.with_state(|state| {
            known
                .iter()
                .find(|companion_id| {
                    state
                        .residency_of(companion_id)
                        .and_then(|residency| residency.presence_client_id.as_ref())
                        .is_some()
                })
                .cloned()
        });
        present.or_else(|| known.first().cloned()).ok_or_else(|| {
            KernelError::not_present("no companion has a loop, so nothing can take the stimulus")
        })
    }

    /// Hands one stimulus to one companion's loop: queued into its inbox when it
    /// may wait, or offered to the running turn when it must not.
    async fn deliver_stimulus(
        &self,
        companion_id: &CompanionId,
        stimulus: &Stimulus,
    ) -> KernelResult<()> {
        let client_id = self
            .inner
            .with_state(|state| {
                state
                    .residency_of(companion_id)
                    .and_then(|residency| residency.presence_client_id.clone())
            })
            .unwrap_or_else(|| ClientId::from(HOST_CLIENT));
        self.offer(companion_id, &client_id, stimulus).await?;
        Ok(())
    }

    /// Writes one queued stimulus into the inbox its loop reads, and keeps the
    /// blobs it names alive. Its expiry becomes the row's own deadline, so one
    /// that waited past it is dropped instead of answered late.
    async fn enqueue_stimulus(
        &self,
        companion_id: &CompanionId,
        stimulus: &Stimulus,
    ) -> KernelResult<()> {
        let payload = serde_json::to_string(stimulus)
            .map_err(|error| KernelError::internal(error.to_string()))?;
        self.inner
            .store
            .enqueue_inbox_item(
                &NewInboxItem {
                    id: format!("{}:{companion_id}", stimulus.id),
                    companion_id: companion_id.clone(),
                    kind: "stimulus".to_owned(),
                    payload_json: payload,
                    ttl_at: stimulus.expires_at.clone(),
                },
                &now_iso8601(),
            )
            .await?;
        refresh_blobs(&self.inner, companion_id).await;
        Ok(())
    }

    /// Writes what the person said into the timeline of everyone present, and
    /// tells every connection about it.
    async fn save_user_words(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
        targets: &[CompanionId],
    ) -> KernelResult<StoredMessage> {
        let message = NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::User,
            companion_id: None,
            speaker_name: prompt::USER_NAME.to_owned(),
            turn_id: None,
            origin_utterance_id: Some(UtteranceId::from(stimulus.id.clone())),
            origin_client_id: Some(client_id.clone()),
            input: word(stimulus, "input"),
            text: stimulus.text.clone().unwrap_or_default(),
            attachments_json: serde_json::to_string(&stimulus.attachments)
                .unwrap_or_else(|_| "[]".to_owned()),
            interrupted: false,
            internal_tool_json: None,
            created_at: now_iso8601(),
        };
        let witnesses = self.witnesses(client_id, targets);
        let saved = self
            .inner
            .store
            .append_message(&message, &witnesses)
            .await?;
        self.inner.with_state(|state| state.message_saved(&saved));
        Ok(saved)
    }

    /// Stops one turn. A turn that is no longer running cannot be named here, so
    /// a later turn is never stopped by an old id.
    pub async fn stop_turn(&self, turn_id: &TurnId) -> KernelResult<()> {
        let companion_id = self
            .inner
            .with_state(|state| {
                state
                    .active_turns()
                    .into_iter()
                    .find(|turn| &turn.turn_id == turn_id)
                    .map(|turn| turn.companion_id)
            })
            .ok_or_else(|| KernelError::not_found(format!("turn {turn_id}")))?;
        if self.send_order(
            &companion_id,
            Order::Stop(StopTarget::Turn(turn_id.clone())),
        ) {
            Ok(())
        } else {
            Err(KernelError::not_found(format!("turn {turn_id}")))
        }
    }

    /// Stops the turns one utterance started.
    pub async fn stop_utterance(&self, utterance_id: &UtteranceId) -> KernelResult<()> {
        if !self.inner.store.has_user_utterance(utterance_id).await? {
            return Err(KernelError::not_found(format!("utterance {utterance_id}")));
        }
        for companion_id in self.companions() {
            self.send_order(
                &companion_id,
                Order::Stop(StopTarget::Utterance(utterance_id.clone())),
            );
        }
        Ok(())
    }

    /// Which companion answers one stimulus (Principle 5 pre-routing): at most
    /// one, by name or id mention on `user.text`, or round-robin otherwise, while
    /// `witnesses()` records the message for every co-present companion.
    async fn targets(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
    ) -> KernelResult<Vec<CompanionId>> {
        let present = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        let Some(target) = &stimulus.target_companion_id else {
            if present.is_empty() {
                return Err(KernelError::not_present(format!(
                    "no companion is on {client_id}"
                )));
            }
            if present.len() == 1 {
                return Ok(present);
            }
            if stimulus.kind == StimulusKind::UserText
                && let Some(text) = stimulus.text.as_deref()
                && let Some(mentioned) = self.find_mentioned_companion(&present, text).await
            {
                return Ok(vec![mentioned]);
            }
            let chosen = self
                .inner
                .with_state(|state| state.pick_round_robin(client_id, &present))
                .ok_or_else(|| {
                    KernelError::not_present(format!("no companion is on {client_id}"))
                })?;
            return Ok(vec![chosen]);
        };
        // The caller refuses a companion that does not exist.
        let known = self.inner.loops.lock().contains_key(target);
        if known && stimulus.kind != StimulusKind::NodeEvent && !present.contains(target) {
            return Err(KernelError::not_present(format!(
                "{target} is not on {client_id}"
            )));
        }
        Ok(vec![target.clone()])
    }

    /// Returns the single companion whose name or id is explicitly mentioned
    /// in `text`, or `None` when zero or multiple match.
    async fn find_mentioned_companion(
        &self,
        present: &[CompanionId],
        text: &str,
    ) -> Option<CompanionId> {
        let companions = self.inner.store.list_companions().await.ok()?;
        let lower = text.to_lowercase();
        let matched: Vec<&CompanionId> = present
            .iter()
            .filter(|id| {
                let name = companions
                    .iter()
                    .find(|companion| &companion.id == *id)
                    .map(|companion| companion.profile.name.to_lowercase());
                lower.contains(&id.as_str().to_lowercase())
                    || name.is_some_and(|name| !name.is_empty() && lower.contains(&name))
            })
            .collect();
        // Zero or several mentions name nobody.
        match matched.as_slice() {
            [only] => Some((*only).clone()),
            _ => None,
        }
    }

    fn witnesses(&self, client_id: &ClientId, targets: &[CompanionId]) -> Vec<CompanionId> {
        let mut witnesses = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        for target in targets {
            if !witnesses.contains(target) {
                witnesses.push(target.clone());
            }
        }
        witnesses
    }
}

/// Whether one stimulus asks for a gesture with no words. Only what something
/// other than the person raises may be: their own words are never answered with
/// a gesture alone, whatever a hook puts in the stimulus.
pub(crate) fn gesture_only(stimulus: &Stimulus) -> bool {
    stimulus.kind != StimulusKind::UserText && flag(stimulus, GESTURE_ONLY)
}

/// A switch a hook set on one stimulus.
fn flag(stimulus: &Stimulus, key: &str) -> bool {
    stimulus
        .metadata
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A word a hook set on one stimulus.
pub(crate) fn word(stimulus: &Stimulus, key: &str) -> Option<String> {
    stimulus
        .metadata
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// What one stimulus says, with the files it came with. Anything but the
/// person's words is marked as news, with how long ago it arrived when `ago`
/// is given.
pub(crate) fn stimulus_text(stimulus: &Stimulus, ago: Option<i64>) -> String {
    let mut text = stimulus.text.clone().unwrap_or_default();
    for file in &stimulus.attachments {
        text.push_str(&attachment_text(file));
    }
    match (stimulus.kind, ago) {
        (StimulusKind::UserText, _) => text,
        (kind, Some(minutes)) => format!(
            "（{kind:?} の知らせ。ユーザーの発言ではありません・{minutes}分前）\n{text}\n\n"
        ),
        (kind, None) => format!("（{kind:?} の知らせ。ユーザーの発言ではありません）\n{text}"),
    }
}

/// One file as the model reads it, whether it came with a stimulus or with a
/// message the prompt projects.
pub(crate) fn attachment_text(file: &Attachment) -> String {
    format!("\n\n（添付ファイル: {}）\n{}", file.name, file.content)
}

/// The stored name of one stimulus kind, as its own serde name: the turn record
/// and the stored message read the same word.
pub(crate) fn stimulus_kind_name(kind: StimulusKind) -> String {
    match serde_json::to_value(kind) {
        Ok(Value::String(name)) => name,
        _ => String::new(),
    }
}

pub(crate) fn stimulus_kind_from_name(name: &str) -> Option<StimulusKind> {
    serde_json::from_value(Value::String(name.to_owned())).ok()
}
