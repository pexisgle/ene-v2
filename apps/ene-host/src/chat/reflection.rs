use crate::{error::invalid, model::Model};
use anyhow::Result;
use ene_core::mind::{Message, Reflection};
use serde_json::json;
use std::time::Duration;

const REFLECTION_TIMEOUT: Duration = Duration::from_secs(45);

pub(super) async fn reflect(
    model: impl std::future::Future<Output = Result<Model>>,
    mut input: serde_json::Value,
    batches: Vec<Vec<Message>>,
) -> Result<Reflection> {
    let model = model.await?;
    let mut combined = Reflection {
        summary: String::new(),
        facts: Vec::new(),
        mind: None,
        cited_memories: Vec::new(),
    };
    for batch in batches {
        input["conversation"] = json!(batch);
        let input_text = serde_json::to_string(&input)?;
        let answered = tokio::time::timeout(
            REFLECTION_TIMEOUT,
            model.text(Reflection::PROMPT, &input_text),
        )
        .await
        .map_err(|_| anyhow::anyhow!("reflection timed out"))??;
        let mut result = Reflection::parse_reply(&answered)?;
        if !result.has_valid_summary() {
            return Err(invalid("invalid summary"));
        }
        input["previous_summary"] = json!(result.summary);
        combined.summary = result.summary;
        combined.facts.extend(
            result
                .facts
                .into_iter()
                .take(Reflection::MAX_FACTS - combined.facts.len()),
        );
        combined.cited_memories.append(&mut result.cited_memories);
        if let Some(patch) = result.mind {
            let combined = combined.mind.get_or_insert_with(Default::default);
            combined.emotion = patch.emotion.or(combined.emotion.take());
            combined.relationship = patch.relationship.or(combined.relationship.take());
            combined.tendencies = patch.tendencies.or(combined.tendencies.take());
            combined.interests = patch.interests.or(combined.interests.take());
        }
    }
    Ok(combined)
}

/// The window's own wording, capped so the search sees the topic rather than
/// every filled word of a long stretch of conversation.
pub(super) fn reflection_snippet(conversation: &[Message]) -> String {
    let mut snippet = String::new();
    for message in conversation.iter().rev() {
        let text = message.text.trim();
        if text.is_empty() {
            continue;
        }
        let separator = usize::from(!snippet.is_empty());
        let end = text.floor_char_boundary(800usize.saturating_sub(snippet.len() + separator));
        if end == 0 {
            break;
        }
        if separator != 0 {
            snippet.push(' ');
        }
        snippet.push_str(&text[..end]);
        if end < text.len() {
            break;
        }
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_core::mind::Role;

    #[test]
    fn a_reflection_snippet_stays_inside_the_search_budget() {
        let message = |text: &str| Message {
            id: String::new(),
            turn_id: String::new(),
            role: Role::User,
            text: text.into(),
            time: 0,
        };
        let conversation = [message("a".repeat(500).as_str()), message(&"b".repeat(500))];
        let conversation = conversation.to_vec();
        let snippet = reflection_snippet(&conversation);
        assert!(snippet.len() <= 800);
        assert!(snippet.starts_with("bbbb"));
        assert_eq!(
            reflection_snippet(&[message(&"a".repeat(800))]),
            "a".repeat(800)
        );
        assert_eq!(
            reflection_snippet(&[message(&"茶".repeat(300))]),
            "茶".repeat(266)
        );
    }
}
