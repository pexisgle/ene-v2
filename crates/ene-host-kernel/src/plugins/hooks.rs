//! The hook chain the registry runs over the plugins: the safety invariants
//! live here — the veto of `before_tool`, the fail-closed `critical` hooks, and
//! the `on_stimulus` patch that may never forge the person's words.

use super::{
    registry::{PluginRegistry, non_empty, own_choice},
    state::{BeforeToolDecision, HookRun, OnStimulusOutcome, PluginHealth},
};
use ene_domain::{
    id::{CompanionId, PluginId},
    safety::{
        Answerer, ApprovalAnswer, FrozenCall, InteractionChoice, Stimulus, StimulusKind,
        ToolApprovalContext,
    },
};
use ene_plugin_abi::{
    descriptor::HookEvent,
    hooks::{
        AfterToolInput, AskRequest, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput,
        OnCompactInput, OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput,
        OnStimulusOutput, PromptContribution,
    },
    host::{BoxFuture, Extension, ExtensionClient, RpcError, WireCodec},
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

impl PluginRegistry {
    /// Runs the `on_stimulus` chain and applies only what a patch may change.
    ///
    /// A hook whose `kinds` do not cover this one is skipped. A stimulus a plugin
    /// alone can drop is withheld while an enabled `critical` hook cannot run, or
    /// one with `drop_on_failure` fails: the `time.idle` the host raises has
    /// nothing else limiting how often the companion would speak up
    /// ([core-concepts](docs/design/core-concepts.md)).
    pub async fn run_on_stimulus(
        &self,
        stimulus: &mut Stimulus,
        cancel: &CancellationToken,
        drop_on_failure: bool,
    ) -> OnStimulusOutcome {
        if stimulus.kind.can_drop()
            && let Some(gap) = self.fail_closed(HookEvent::OnStimulus)
        {
            tracing::warn!(
                gap,
                kind = ?stimulus.kind,
                "an enabled critical stimulus hook cannot run, so a droppable stimulus is withheld"
            );
            return OnStimulusOutcome::Drop;
        }
        for run in self.subscribers(HookEvent::OnStimulus) {
            if !run.subscription.kinds.is_empty()
                && !run.subscription.kinds.contains(&stimulus.kind)
            {
                continue;
            }
            let input = OnStimulusInput {
                stimulus: stimulus.clone(),
            };
            let answer = self
                .run_hook(&run, cancel, |extension| {
                    Box::pin(extension.on_stimulus(input))
                })
                .await;
            if answer_stimulus(stimulus, &run, answer, drop_on_failure) == OnStimulusOutcome::Drop {
                return OnStimulusOutcome::Drop;
            }
        }
        OnStimulusOutcome::Continue
    }

    /// Runs the `before_turn` chain and answers its two slots, sorted by id.
    ///
    /// A hook that fails or times out contributes the prefix it gave this
    /// companion last, so the prompt still opens exactly as the provider cached
    /// it: one slow hook does not throw the prefix cache away.
    pub async fn run_before_turn(
        &self,
        input: &BeforeTurnInput,
        cancel: &CancellationToken,
    ) -> (Vec<(PluginId, String)>, Vec<(PluginId, String)>) {
        let mut prefixes = Vec::new();
        let mut tails = Vec::new();
        for run in self.subscribers(HookEvent::BeforeTurn) {
            let contribution = self
                .run_hook(&run, cancel, |extension| {
                    Box::pin(extension.before_turn(input.clone()))
                })
                .await;
            let prefix = match contribution {
                Ok(PromptContribution {
                    static_prefix,
                    dynamic_tail,
                }) => {
                    if let Some(tail) = non_empty(dynamic_tail) {
                        tails.push((run.plugin_id.clone(), tail));
                    }
                    // The kept prefix follows what the plugin says now, and goes
                    // when it says nothing, so it never describes a history that
                    // is gone.
                    let key = (run.plugin_id.clone(), input.companion_id.clone());
                    let prefix = non_empty(static_prefix);
                    match &prefix {
                        Some(text) => self.prefixes.write().insert(key, text.clone()),
                        None => self.prefixes.write().remove(&key),
                    };
                    prefix
                }
                Err(error) => {
                    tracing::warn!(%error, plugin = %run.plugin_id, "a before_turn hook failed");
                    self.prefixes
                        .read()
                        .get(&(run.plugin_id.clone(), input.companion_id.clone()))
                        .cloned()
                }
            };
            if let Some(text) = prefix {
                prefixes.push((run.plugin_id.clone(), text));
            }
        }
        prefixes.sort_by(|left, right| left.0.cmp(&right.0));
        tails.sort_by(|left, right| left.0.cmp(&right.0));
        (prefixes, tails)
    }

    /// Forgets the kept prefixes of one companion, or of every companion when
    /// none is named: the history they describe is gone.
    pub fn forget_companion_prefixes(&self, companion_id: Option<&CompanionId>) {
        match companion_id {
            Some(companion_id) => self
                .prefixes
                .write()
                .retain(|(_, companion), _| companion != companion_id),
            None => self.prefixes.write().clear(),
        }
    }

    /// Forgets the prefixes one plugin gave, because its own data or its own
    /// settings changed under them.
    pub(super) fn forget_plugin_prefixes(&self, plugin_id: &PluginId) {
        self.prefixes
            .write()
            .retain(|(plugin, _), _| plugin != plugin_id);
    }

    /// Runs the `before_tool` pipeline: fail-closed first, then the veto chain.
    ///
    /// The chain never stops at an `Ask`, because a later `Deny` must still be
    /// heard; the asks of the whole chain become one confirmation instead. When
    /// the person has answered, the asks that answer covers are settled, so only
    /// what is left is asked again.
    pub async fn run_before_tool(
        &self,
        call: &FrozenCall,
        approval: &ToolApprovalContext,
        cancel: &CancellationToken,
    ) -> BeforeToolDecision {
        if let Some(gap) = self.fail_closed(HookEvent::BeforeTool) {
            return BeforeToolDecision::Deny(format!("refused while {gap}"));
        }
        let mut asked: Vec<(PluginId, AskRequest)> = Vec::new();
        for run in self.subscribers(HookEvent::BeforeTool) {
            let input = BeforeToolInput {
                call: call.clone(),
                context: ToolApprovalContext {
                    answer: approval.answer.as_ref().map(|answer| ApprovalAnswer {
                        answerer: answer.answerer,
                        // A choice belongs to the hook that offered it, so no
                        // hook can read another plugin's permission as its own.
                        choice_id: own_choice(&run.plugin_id, answer.choice_id.as_deref()),
                    }),
                    ..approval.clone()
                },
            };
            match self
                .run_hook(&run, cancel, |extension| {
                    Box::pin(extension.before_tool(input))
                })
                .await
            {
                Ok(BeforeToolVerdict::Allow) => {}
                Ok(BeforeToolVerdict::Deny { reason }) => {
                    return BeforeToolDecision::Deny(reason);
                }
                Ok(BeforeToolVerdict::Ask(request)) => {
                    if !settled(approval.answer.as_ref(), request.answerer) {
                        asked.push((run.plugin_id.clone(), request));
                    }
                }
                Err(error) => {
                    if run.subscription.critical {
                        return BeforeToolDecision::Deny(format!(
                            "refused because {} is down: {error}",
                            run.plugin_id
                        ));
                    }
                    tracing::warn!(%error, plugin = %run.plugin_id, "an advisory tool hook failed");
                }
            }
        }
        if asked.is_empty() {
            return BeforeToolDecision::Allow;
        }
        // One ask can only be answered by the person when any hook asked for
        // the person, and the ids carry the plugin that offered them.
        let answerer = if asked
            .iter()
            .any(|(_, request)| request.answerer == Answerer::User)
        {
            Answerer::User
        } else {
            Answerer::Companion
        };
        let reasons = asked
            .iter()
            .map(|(_, request)| request.reason.clone())
            .collect();
        let choices = asked
            .into_iter()
            .flat_map(|(plugin_id, request)| {
                request
                    .choices
                    .into_iter()
                    .map(move |choice| InteractionChoice {
                        id: format!("{plugin_id}/{}", choice.id),
                        ..choice
                    })
            })
            .collect();
        BeforeToolDecision::Ask {
            answerer,
            reasons,
            choices,
        }
    }

    /// Runs the `after_tool` audit hooks, best effort.
    ///
    /// The turn hands over a token of its own rather than the one that stops
    /// it, so an audit entry is still written when the person stops the turn the
    /// call belonged to.
    pub async fn run_after_tool(&self, input: &AfterToolInput, cancel: &CancellationToken) {
        for run in self.subscribers(HookEvent::AfterTool) {
            if let Err(error) = self
                .run_hook(&run, cancel, |extension| {
                    Box::pin(extension.after_tool(input.clone()))
                })
                .await
            {
                tracing::warn!(%error, plugin = %run.plugin_id, "an after_tool hook failed");
            }
        }
    }

    /// The enabled, healthy plugins whose `on_compact` hook hears a compaction,
    /// in id order.
    pub fn on_compact_plugins(&self) -> Vec<PluginId> {
        self.subscribers(HookEvent::OnCompact)
            .into_iter()
            .map(|run| run.plugin_id)
            .collect()
    }

    /// Runs one plugin's `on_compact` hook over one chunk, and answers whether
    /// it finished it: a plugin that is off, down or failing has finished
    /// nothing, and what it was handed is offered again next time.
    pub async fn run_on_compact_for(
        &self,
        plugin_id: &PluginId,
        input: &OnCompactInput,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(run) = self
            .subscribers(HookEvent::OnCompact)
            .into_iter()
            .find(|run| &run.plugin_id == plugin_id)
        else {
            return false;
        };
        match self
            .run_hook(&run, cancel, |extension| {
                Box::pin(extension.on_compact(input.clone()))
            })
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    %error,
                    plugin = %plugin_id,
                    "an on_compact hook did not finish, so its range is offered again"
                );
                false
            }
        }
    }

    /// Tells the plugins that conversation data was erased, and answers the ones
    /// that did not confirm, so the erasure is not reported as complete.
    ///
    /// `only` names the single plugin whose own data was erased: resetting one
    /// plugin's data is not a reason to disturb the rest of the chain.
    pub async fn run_on_history_erased(
        &self,
        only: Option<&PluginId>,
        input: &OnHistoryErasedInput,
        cancel: &CancellationToken,
    ) -> Vec<PluginId> {
        self.notify(HookEvent::OnHistoryErased, only, cancel, |extension| {
            Box::pin(extension.on_history_erased(input.clone()))
        })
        .await
    }

    /// Tells every plugin one companion was deleted, and answers the failures.
    pub async fn run_on_companion_deleted(
        &self,
        companion_id: &CompanionId,
        cancel: &CancellationToken,
    ) -> Vec<PluginId> {
        let input = OnCompanionDeletedInput {
            companion_id: companion_id.clone(),
        };
        self.notify(HookEvent::OnCompanionDeleted, None, cancel, |extension| {
            Box::pin(extension.on_companion_deleted(input.clone()))
        })
        .await
    }

    /// Whether an enabled, healthy plugin hears `event` for `kind` right now.
    ///
    /// A subscription that declares no `kinds` hears every one, exactly as the
    /// chain runs it.
    pub fn subscribes_to(&self, event: HookEvent, kind: StimulusKind) -> bool {
        self.subscribers(event)
            .into_iter()
            .any(|run| run.subscription.kinds.is_empty() || run.subscription.kinds.contains(&kind))
    }

    /// Tells the plugins that subscribe to one notification, and answers the
    /// plugins that did not confirm.
    ///
    /// `only` names the single plugin a reset of its own data concerns; every
    /// other plugin is left alone.
    async fn notify(
        &self,
        event: HookEvent,
        only: Option<&PluginId>,
        cancel: &CancellationToken,
        hook: impl Fn(&ExtensionClient<WireCodec>) -> BoxFuture<'_, Result<(), RpcError>>,
    ) -> Vec<PluginId> {
        let mut failed = Vec::new();
        for run in self
            .subscribers(event)
            .into_iter()
            .filter(|run| only.is_none_or(|only| &run.plugin_id == only))
        {
            if let Err(error) = self.run_hook(&run, cancel, &hook).await {
                tracing::warn!(
                    %error,
                    plugin = %run.plugin_id,
                    event = ?event,
                    "a notification hook failed"
                );
                failed.push(run.plugin_id);
            }
        }
        failed
    }

    /// Every hook of `event` to run, by ascending priority then plugin id.
    fn subscribers(&self, event: HookEvent) -> Vec<HookRun> {
        let mut runs: Vec<HookRun> = self
            .slots()
            .iter()
            .filter_map(|slot| slot.hook(event))
            .collect();
        runs.sort_by(|left, right| {
            left.subscription
                .priority
                .cmp(&right.subscription.priority)
                .then_with(|| left.plugin_id.cmp(&right.plugin_id))
        });
        runs
    }

    /// Why an enabled critical hook of `event` cannot run, if it cannot.
    fn fail_closed(&self, event: HookEvent) -> Option<String> {
        let failures = self.load_failures.read();
        self.slots().into_iter().find_map(|slot| {
            if !slot.saved.0.enabled || !slot.saved.0.critical_hooks.contains(&event) {
                return None;
            }
            match &slot.loaded {
                None => Some(match failures.get(&slot.id) {
                    Some(reason) => format!("{} failed to load: {reason}", slot.id),
                    None => format!("{} is not loaded this run", slot.id),
                }),
                Some(plugin) => match &plugin.health {
                    PluginHealth::Tripped { reason } => {
                        Some(format!("{} is down: {reason}", slot.id))
                    }
                    PluginHealth::Healthy => None,
                },
            }
        })
    }

    /// Runs one hook of one plugin with its own timeout, and stops it with the
    /// turn. A plugin with no extension has nothing to answer with, which its
    /// `critical` subscription turns into a refusal.
    ///
    /// The hook travels over the plugin's own `Extension` client, so a hook of
    /// a built-in plugin in this process and one of an external plugin over a
    /// connection take exactly this path. A failure keeps the plugin's own
    /// message, which a `critical` subscription turns into a refusal.
    async fn run_hook<T>(
        &self,
        run: &HookRun,
        cancel: &CancellationToken,
        hook: impl FnOnce(&ExtensionClient<WireCodec>) -> BoxFuture<'_, Result<T, RpcError>>,
    ) -> anyhow::Result<T> {
        let Some(extension) = run.plugin.extension() else {
            return Err(anyhow::anyhow!("{} offers no extension", run.plugin_id));
        };
        let timeout = Duration::from_millis(u64::from(run.subscription.timeout_ms.max(1)));
        let outcome = tokio::select! {
            result = tokio::time::timeout(timeout, hook(&extension)) => result,
            () = cancel.cancelled() => {
                return Err(anyhow::anyhow!("the turn was stopped before the hook answered"));
            }
        };
        match outcome {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(error)) => Err(anyhow::Error::new(error)),
            Err(_) => Err(anyhow::anyhow!(
                "the `{}` hook did not answer in {} ms",
                run.plugin_id,
                run.subscription.timeout_ms
            )),
        }
    }
}

/// Whether the answer settles an ask meant for `answerer`: the person settles
/// every ask, the companion only its own.
fn settled(answer: Option<&ApprovalAnswer>, answerer: Answerer) -> bool {
    answer
        .is_some_and(|answer| answer.answerer == Answerer::User || answerer == Answerer::Companion)
}

/// One `on_stimulus` answer: a patch is applied, and only a kind the host may
/// withhold goes, whether a hook asked for it or failed. What the person said,
/// or what a plugin was asked to deliver, may not disappear for a hook's bug.
fn answer_stimulus(
    stimulus: &mut Stimulus,
    run: &HookRun,
    answer: anyhow::Result<OnStimulusOutput>,
    drop_on_failure: bool,
) -> OnStimulusOutcome {
    match answer {
        Ok(OnStimulusOutput::Continue) => OnStimulusOutcome::Continue,
        Ok(OnStimulusOutput::Mutate { patch }) => {
            stimulus.apply_patch(patch);
            OnStimulusOutcome::Continue
        }
        Ok(OnStimulusOutput::Drop) => {
            if stimulus.kind.can_drop() {
                return OnStimulusOutcome::Drop;
            }
            tracing::warn!(
                plugin = %run.plugin_id,
                kind = ?stimulus.kind,
                "the hook asked to drop a stimulus that may never be dropped; it continues"
            );
            OnStimulusOutcome::Continue
        }
        Err(error) => {
            if (run.subscription.critical || drop_on_failure) && stimulus.kind.can_drop() {
                tracing::warn!(
                    %error,
                    plugin = %run.plugin_id,
                    kind = ?stimulus.kind,
                    "a stimulus hook failed, so a stimulus that may be withheld is"
                );
                return OnStimulusOutcome::Drop;
            }
            tracing::warn!(
                %error,
                plugin = %run.plugin_id,
                kind = ?stimulus.kind,
                critical = run.subscription.critical,
                "a stimulus hook failed; the stimulus continues"
            );
            OnStimulusOutcome::Continue
        }
    }
}
