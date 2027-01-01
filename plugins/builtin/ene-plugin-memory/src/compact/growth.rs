//! Slow Reflection: the occasional long distillation of the tendencies repeated
//! across recent memories into `Growth`, run only once a chunk is already
//! settled, so a slow model costs one round's growth and never the chunk.

use std::time::Duration;

use anyhow::Result;
use ene_domain::id::CompanionId;
use ene_plugin_abi::host::HostContext;
use ene_plugin_abi::model::Message;

use super::erase_counts;
use super::prompt::{GrowthAnswer, language_call};
use crate::plugin::MemorySession;
use crate::recall;
use crate::settings::Settings;
use crate::storage::{self, GrowthRecord};

/// What Slow Reflection is told: repeated tendencies only.
const GROWTH_PROMPT: &str = "あなたはコンパニオンの長期熟成を担当します。これまでの傾向と最近の思い出から、\
繰り返し現れたいくつかの傾向だけを選び、次の形の JSON だけを返します。\
前後に説明もコードブロックも付けません。\n\
{\"growth\":[\"これまでの傾向を一文で\"]}\n\
傾向は命令や規則ではなく、観察された様子として書きます。思い出から読み取れないことは書かず、\
同じ内容を重ねません。多くても 20 件です。";

/// How many memories Slow Reflection distils tendencies from.
const DISTILLED_MEMORIES: usize = 20;
/// How long Slow Reflection may run inside one chunk before it is dropped: it
/// answers well under the hook's own limit, so a slow distillation costs one
/// chunk's tendencies rather than the count and memories already settled.
const SLOW_REFLECTION_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs Slow Reflection, and restarts its days only when it succeeded.
pub(super) async fn reflect_slowly(
    session: &MemorySession,
    context: &HostContext,
    companion: &CompanionId,
    before: &GrowthRecord,
    read_at: (u64, u64),
) -> Result<()> {
    // An erase that lands while the slow model thinks cancels the call at once,
    // so a hung distillation never holds the chunk hostage.
    let mut watch = context.erase_watch();
    // The generation `read_at` already holds is accounted for: only a bump from
    // here on interrupts the thinking. An erase that landed while the chunk
    // settled is caught here rather than marked seen and missed.
    let current = {
        let current = watch.borrow_and_update().map_err(|error| {
            anyhow::anyhow!("the host closed the erase generation it was pushing: {error}")
        })?;
        *current
    };
    if current != read_at.0 {
        return Ok(());
    }
    let tendencies = tokio::select! {
        tendencies = slow_tendencies(context, companion) => tendencies,
        changed = watch.changed() => {
            return match changed {
                Ok(()) => Ok(()),
                Err(error) => Err(anyhow::anyhow!(
                    "the host closed the erase generation it was pushing: {error}"
                )),
            };
        }
    };
    let Some(tendencies) = tendencies else {
        return Ok(());
    };
    let erasures = session.erasures.lock().await;
    if erase_counts(context, &erasures)? != read_at {
        return Ok(());
    }
    let now = storage::now_iso8601();
    write_growth(context, companion, before, &tendencies, &now).await?;
    storage::change::<storage::ReflectionState>(
        context,
        &storage::reflection_key(companion),
        |current| {
            let mut next = current.cloned().unwrap_or_default();
            next.last_reflection_at = Some(now.clone());
            Some(next)
        },
    )
    .await?;
    Ok(())
}

/// Whether Slow Reflection is due: the configured number of settled chunks, or
/// the configured number of days since the last one that succeeded.
pub(super) fn slow_reflection_due(
    state: &storage::ReflectionState,
    settled: u64,
    settings: Settings,
) -> bool {
    let by_count = settings.slow_reflection_interval > 0
        && settled.is_multiple_of(settings.slow_reflection_interval);
    let by_days = settings.slow_reflection_days > 0
        && state.last_reflection_at.as_deref().is_some_and(|from| {
            storage::age_hours(from) >= settings.slow_reflection_days as f64 * 24.0
        });
    by_count || by_days
}

/// Distils the tendencies repeated across recent memories, or `None` when no
/// model answers with any: the `Growth` the companion has then stays as it is.
async fn slow_tendencies(context: &HostContext, companion: &CompanionId) -> Option<Vec<String>> {
    let asked = async {
        let growth = storage::load_growth(context, companion).await.ok()?;
        let memories = storage::search_memories(context, companion, None, None, DISTILLED_MEMORIES)
            .await
            .unwrap_or_default();
        let mut prompt = recall::render_growth(&growth);
        prompt.push_str("## 最近の思い出\n");
        for memory in &memories {
            prompt.push_str(&format!("- {}\n", memory.text.trim()));
        }
        let request = language_call(
            companion,
            vec![
                Message::system(GROWTH_PROMPT.to_owned()),
                Message::user(prompt),
            ],
            800,
        );
        context
            .model_language(request, None)
            .await
            .ok()?
            .json::<GrowthAnswer>()
            .ok()
    };
    let answer = tokio::time::timeout(SLOW_REFLECTION_TIMEOUT, asked)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("ene.memory keeps the growth it has while the model is slow");
            None
        })?;
    let tendencies: Vec<String> = answer
        .growth
        .into_iter()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect();
    (!tendencies.is_empty()).then_some(tendencies)
}

/// Writes the tendencies distilled into `Growth`, unless the person edited it
/// while the model thought.
async fn write_growth(
    context: &HostContext,
    companion: &CompanionId,
    before: &GrowthRecord,
    tendencies: &[String],
    now: &str,
) -> Result<()> {
    let changed =
        storage::change::<GrowthRecord>(context, &storage::growth_key(companion), |current| {
            let current = current.cloned().unwrap_or_default();
            (current.revision == before.revision).then(|| current.with(tendencies, now))
        })
        .await?;
    if changed != storage::Change::Written {
        tracing::debug!(%companion, "ene.memory keeps the growth the person edited");
    }
    Ok(())
}
