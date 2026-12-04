use super::*;
use ene_core::policy::{DialogueApproval, normalize_dialogue_answer, parse_dialogue_approval};

pub(crate) async fn policy_tool(
    actor: &mut Actor,
    dialogue: &Dialogue,
    args: &Map<String, Value>,
) -> Result<String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let cards: Vec<_> = actor
        .approvals
        .pending
        .values()
        .filter(|pending| pending.card.companion_id == dialogue.companion)
        .collect();
    if text("action") == "list" {
        return Ok(serde_json::to_string(
            &cards.iter().map(|card| &card.card).collect::<Vec<_>>(),
        )?);
    }
    let direct = dialogue
        .direct
        .as_deref()
        .ok_or_else(|| denied("approval requires a direct user message"))?;
    let quote = text("quote").trim();
    if quote.is_empty() || !direct.contains(quote) {
        return Err(denied("approval lacks a direct quotation"));
    }
    if text("action") == "add_text"
        && quote == direct.trim()
        && (quote.starts_with("ポリシーに追加:")
            || quote.starts_with("Policy:")
            || quote.trim_end_matches('。').ends_with("していいよ")
            || quote.trim_end_matches('。').ends_with("して構いません"))
    {
        let mut policy = actor
            .settings()
            .await?
            .policy
            .into_option()
            .unwrap_or_default();
        let addition = quote
            .strip_prefix("ポリシーに追加:")
            .or_else(|| quote.strip_prefix("Policy:"))
            .unwrap_or(quote);
        if addition.trim().is_empty() {
            return Err(invalid("missing policy text"));
        }
        let revision = policy.revision;
        policy.entries.push(w::PolicyEntry {
            id: id(),
            text: addition.trim().to_owned(),
            ..Default::default()
        });
        actor
            .put_policy(w::PolicyChange {
                mutation: Some(w::Mutation {
                    request_key: id(),
                    revision,
                    ..Default::default()
                })
                .into(),
                policy: Some(policy).into(),
                ..Default::default()
            })
            .await?;
        let mut db = actor.db.acquire().await?;
        store::audit(&mut db, "policy", "updated", "dialogue").await?;
        actor.emit(Payload::Notice(Box::new(w::Notice {
            companion_id: dialogue.companion.clone(),
            text: "自由文ポリシーを更新しました。".into(),
            ..Default::default()
        })));
        return Ok("Policy updated.".into());
    }
    let action = text("action");
    let normalized = normalize_dialogue_answer(direct);
    let direct_choice = match parse_dialogue_approval(direct, text("id")) {
        DialogueApproval::Allow => Choice::Allow,
        DialogueApproval::Deny => Choice::Deny,
        DialogueApproval::TargetMismatch => return Err(denied("approval target is ambiguous")),
        DialogueApproval::Unclear => return Err(denied("approval was not explicit")),
    };
    if !matches!(
        (action, direct_choice),
        ("allow", Choice::Allow) | ("deny", Choice::Deny)
    ) {
        return Err(denied("approval choice differs from direct input"));
    }
    let pending = cards
        .iter()
        .find(|pending| {
            pending.card.id == text("id")
                && (cards.len() == 1 || normalized.contains(&pending.card.id))
        })
        .ok_or_else(|| denied("approval target is ambiguous"))?;
    answer_from(
        actor,
        w::ApprovalAnswer {
            mutation: crate::chat::mutation(),
            id: pending.card.id.clone(),
            digest: pending.card.digest.clone(),
            choice: direct_choice.into(),
            ..Default::default()
        },
        "dialogue",
    )
    .await?;
    Ok("Approval recorded.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_core::policy::Target;
    use serde_json::json;

    fn pending(actor: &Actor, id: &str) -> Result<(Pending, oneshot::Receiver<Option<u64>>)> {
        let action = Action::new(
            Target {
                receiver: "workspace/local".into(),
                revision: "rev-1".into(),
                operation: "work.write".into(),
                effect: Effect::Write,
                device: None,
            },
            serde_json::from_value(json!({"path": "notes.md"}))?,
        )?;
        let (response, answered) = oneshot::channel();
        let card = w::Approval {
            id: id.into(),
            companion_id: "companion".into(),
            digest: action.digest()?,
            operation: "work.write".into(),
            ..Default::default()
        };
        let pending = Pending {
            card,
            card_only: false,
            action,
            revision: actor.approvals.revision,
            response,
        };
        Ok((pending, answered))
    }

    fn dialogue(direct: &str) -> Dialogue {
        Dialogue::typed("companion", direct)
    }

    fn answer(direct: &str, id: &str) -> Map<String, Value> {
        let mut args = Map::new();
        args.insert("action".into(), json!("allow"));
        args.insert("quote".into(), json!(direct.trim()));
        args.insert("id".into(), json!(id));
        args
    }

    #[tokio::test]
    async fn a_dialogue_answer_only_approves_the_card_it_names() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let (first, mut first_answer) = pending(actor, "card-a")?;
                let (second, _second_answer) = pending(actor, "card-b")?;
                actor.approvals.pending.insert("card-a".into(), first);
                actor.approvals.pending.insert("card-b".into(), second);
                for refused in [
                    "approve",
                    "approve  card-a",
                    "approve card-a .",
                    "approve card-b",
                    "deny card-a",
                    "approve card-a please",
                ] {
                    let outcome =
                        policy_tool(actor, &dialogue(refused), &answer(refused, "card-a")).await;
                    assert!(outcome.is_err(), "{refused:?}");
                }
                assert!(actor.approvals.pending.contains_key("card-a"));
                let direct = "Approve card-a。";
                policy_tool(actor, &dialogue(direct), &answer(direct, "card-a")).await?;
                assert!(!actor.approvals.pending.contains_key("card-a"));
                assert!(actor.approvals.pending.contains_key("card-b"));
                assert!(first_answer.try_recv()?.is_some());
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
