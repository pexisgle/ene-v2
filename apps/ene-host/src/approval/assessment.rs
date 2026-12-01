use super::{AssessmentInput, Operation, map_rule};
use crate::error::denied;
use anyhow::Result;
use ene_core::policy::{Action, assessment};
use std::time::Duration;
use tokio::sync::Semaphore;

/// How many Stage-2 assessments may hold a model at once.
static ASSESSMENT_LIMIT: Semaphore = Semaphore::const_new(8);
/// Stage-2 budget; a slower ruling fails closed into the approval card.
const ASSESSMENT_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs the Stage-2 ruling under the concurrency limit, the timeout and the
/// cancellation of the operation. Anything short of a confident allow fails
/// closed to the approval card.
pub(super) async fn assess(
    input: AssessmentInput,
    operation: &Operation,
    action: &Action,
) -> Result<bool> {
    let Some((selection, connection)) = input.assessment else {
        return Ok(false);
    };
    let policy = std::iter::once(input.policy.text.as_str())
        .chain(input.policy.entries.iter().map(|entry| entry.text.as_str()));
    let rules = input
        .rules
        .iter()
        .map(map_rule)
        .collect::<Result<Vec<_>>>()?;
    let Some(data) = assessment::payload(action, &operation.brief, policy, &rules)? else {
        return Ok(false);
    };
    let work = async {
        let _permit = ASSESSMENT_LIMIT
            .acquire()
            .await
            .map_err(|_| denied("assessment capacity closed"))?;
        let model = input.models.model(selection, connection).await?;
        let reply = model.text(assessment::PROMPT, &data).await?;
        assessment::permits(&reply)
    };
    tokio::select! {
        () = operation.cancel.cancelled() => Err(denied("operation cancelled")),
        result = tokio::time::timeout(ASSESSMENT_TIMEOUT, work) => Ok(matches!(result, Ok(Ok(true)))),
    }
}
