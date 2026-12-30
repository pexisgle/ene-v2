//! The pass budget as the plugin's own key-value store keeps it: one record
//! per companion, so a restart does not hand out a fresh day and the interval
//! survives the host restarting.
//!
//! A record is saved as settings-class data because it holds no conversation
//! text — only when the companion last passed a stimulus, the local day and its
//! count, and how many passes went unanswered — so a history erase keeps it.
//! Every failure here is logged and swallowed: a store that cannot answer must
//! never block the attention layer.

use std::collections::BTreeMap;
use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::HostContext;

use crate::throttle::Budget;

/// The key prefix every saved budget sits under.
pub(crate) const STORAGE_PREFIX: &str = "budget/";

/// The key one companion's record is saved under; the budget of a stimulus
/// with no target companion sits under the bare prefix.
fn storage_key(companion: Option<&CompanionId>) -> String {
    match companion {
        Some(id) => format!("{STORAGE_PREFIX}{}", id.as_str()),
        None => STORAGE_PREFIX.to_owned(),
    }
}

/// The companion one saved key belongs to, so a record loads back onto the
/// budget it came from; `None` covers the unnamed budget as well as a key that
/// is not a budget at all.
fn companion_of(key: &str) -> Option<Option<CompanionId>> {
    let rest = key.strip_prefix(STORAGE_PREFIX)?;
    Some((!rest.is_empty()).then(|| CompanionId::from(rest)))
}

/// Loads every saved budget, skipping a record that no longer decodes: one
/// unreadable record must not keep the plugin from starting or reset the
/// budgets that still read.
pub(crate) async fn load_all(
    context: &Arc<dyn HostContext>,
) -> BTreeMap<Option<CompanionId>, Budget> {
    let keys = match context.storage_list(Some(STORAGE_PREFIX)).await {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, "ene.perception could not list its saved budgets");
            return BTreeMap::new();
        }
    };
    let mut budgets = BTreeMap::new();
    for key in keys {
        let Some(companion) = companion_of(&key) else {
            continue;
        };
        match load(context, &key).await {
            Ok(Some(budget)) => {
                budgets.insert(companion, budget);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %key, "ene.perception skips a saved budget it cannot read");
            }
        }
    }
    budgets
}

/// Loads one saved budget, when the key still holds one.
async fn load(context: &Arc<dyn HostContext>, key: &str) -> anyhow::Result<Option<Budget>> {
    let value = context.storage_get(key).await?;
    Ok(value.map(serde_json::from_value).transpose()?)
}

/// Saves one companion's budget.
pub(crate) async fn save(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
    budget: &Budget,
) -> anyhow::Result<()> {
    let value = serde_json::to_value(budget)?;
    context
        .storage_set(&storage_key(companion), value, DataClass::Settings)
        .await
}

/// Deletes one companion's budget; deleting a missing record succeeds.
pub(crate) async fn delete(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> anyhow::Result<()> {
    context.storage_delete(&storage_key(Some(companion))).await
}
