//! The pass budget as the plugin's own key-value store keeps it: one record per
//! companion, so a restart continues the interval and the day instead of
//! handing out a fresh budget.
//!
//! A record is saved as settings-class data because it holds no conversation
//! text, so a history erase keeps it. Every failure here is logged and
//! swallowed: a store that cannot answer must never block the attention layer.

use std::collections::BTreeMap;
use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::HostContext;

use crate::throttle::{Budget, Key};

/// The key prefix every saved budget sits under; the budget of a stimulus with
/// no target companion sits under the bare prefix.
const PREFIX: &str = "budget/";

/// The key one companion's record is saved under.
fn storage_key(companion: Option<&CompanionId>) -> String {
    match companion {
        Some(id) => format!("{PREFIX}{}", id.as_str()),
        None => PREFIX.to_owned(),
    }
}

/// The companion one saved key belongs to, so a record loads back onto the
/// budget it came from; `None` also covers a key that is not a budget at all.
fn companion_of(key: &str) -> Option<Key> {
    let rest = key.strip_prefix(PREFIX)?;
    Some((!rest.is_empty()).then(|| CompanionId::from(rest)))
}

/// Loads every saved budget, skipping a record that no longer decodes: one
/// unreadable record must not keep the plugin from starting or reset the
/// budgets that still read.
pub(crate) async fn load_all(context: &Arc<dyn HostContext>) -> BTreeMap<Key, Budget> {
    let Ok(keys) = context.storage_list(Some(PREFIX)).await else {
        tracing::warn!("ene.perception could not list its saved budgets");
        return BTreeMap::new();
    };
    let mut saved = BTreeMap::new();
    for key in keys {
        let Some(companion) = companion_of(&key) else {
            continue;
        };
        let loaded = match context.storage_get(&key).await {
            Ok(Some(value)) => serde_json::from_value::<Budget>(value).map_err(Into::into),
            Ok(None) => continue,
            Err(error) => Err(error),
        };
        match loaded {
            Ok(budget) => drop(saved.insert(companion, budget)),
            Err(error) => {
                tracing::warn!(%error, %key, "ene.perception skips a saved budget it cannot read");
            }
        }
    }
    saved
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
