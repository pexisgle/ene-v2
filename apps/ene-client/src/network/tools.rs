//! What this desktop offers a companion: the tools of the work folder, the
//! body, and what the plugins add.

use super::Output;
use crate::{
    body,
    motions::Catalog,
    overlay::Overlay,
    plugins::{ClientPlugin, Running},
    preferences::Preferences,
    workspace::Workspace,
};
use anyhow::Result;
use ene_rpc as w;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct Tools {
    /// The folder the person chose to work in, or none for the usual one.
    chosen: Option<PathBuf>,
    workspace: Option<Arc<Workspace>>,
    pub(super) overlay: Overlay,
    motions: Arc<Catalog>,
    pub(super) plugins: watch::Receiver<Running>,
}

impl Tools {
    pub(crate) fn new(
        preferences: &Preferences,
        overlay: Overlay,
        motions: Arc<Catalog>,
        plugins: watch::Receiver<Running>,
    ) -> Self {
        let chosen = preferences.workspace.clone();
        Self {
            workspace: Workspace::probe(chosen.as_deref()).map(Arc::new),
            chosen,
            overlay,
            motions,
            plugins,
        }
    }

    /// Offers the folder the person chose last.
    pub(super) fn follow(&mut self, preferences: &Preferences) {
        if self.chosen != preferences.workspace {
            self.chosen.clone_from(&preferences.workspace);
            self.workspace = Workspace::probe(self.chosen.as_deref()).map(Arc::new);
        }
    }

    /// What to declare now, `sense` first, and the names of what the host would not
    /// take.
    pub(super) fn capabilities(
        &self,
        sense: Option<w::Capability>,
    ) -> (Vec<w::Capability>, Vec<String>) {
        let mut capabilities = Vec::from_iter(sense);
        if let Some(workspace) = &self.workspace {
            capabilities.extend(workspace.specs());
        }
        if let Some(shown) = self.overlay.shown().borrow().as_ref() {
            capabilities.extend(body::capabilities(&self.motions, shown));
        }
        let plugins = self.plugins.borrow();
        capabilities.extend(plugins.iter().flat_map(ClientPlugin::capabilities));
        declarable(capabilities)
    }

    /// Runs one operation where its capability comes from. The answer is what
    /// the model reads, and the one picture a call may carry.
    pub(super) async fn run(&self, operation: &w::DeviceOperation) -> Result<Output> {
        let args = serde_json::from_str(&operation.arguments_json)?;
        let (capability, companion) = (&operation.capability, &operation.companion_id);
        if let Some(workspace) = &self.workspace
            && workspace.serves(capability)
        {
            return workspace.clone().run(capability, args).await;
        }
        let plugins = self.plugins.borrow().clone();
        if let Some(plugin) = plugins.iter().find(|plugin| plugin.serves(capability)) {
            return plugin.run_tool(capability, args, companion).await;
        }
        for cue in body::cues(capability, &args, &self.motions)? {
            self.overlay.perform(companion, cue).await?;
        }
        Ok(json!({"applied": true}).into())
    }
}

/// The capabilities the host takes, in their order, and the names of the others.
/// The host refuses a declaration whole, so one tool of a plugin would otherwise
/// cost the device its body and its work folder.
fn declarable(offered: Vec<w::Capability>) -> (Vec<w::Capability>, Vec<String>) {
    let mut declared: Vec<w::Capability> = Vec::new();
    let mut left_out = Vec::new();
    for capability in offered {
        if declared.len() < w::DeviceHello::MAX_CAPABILITIES
            && capability.is_valid()
            && declared.iter().all(|known| known.name != capability.name)
        {
            declared.push(capability);
        } else {
            left_out.push(capability.name);
        }
    }
    (declared, left_out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: String) -> w::Capability {
        w::Capability {
            name,
            schema_json: "{}".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_tool_the_host_would_not_take_is_left_out_and_never_the_body() {
        let body = named("body.motion".into());
        let broken = w::Capability {
            schema_json: json!({"anyOf": []}).to_string(),
            ..named("plugin.party.broken".into())
        };
        let fine = named("plugin.party.fine".into());
        let offered = vec![body.clone(), broken, fine.clone(), fine.clone()];
        let left_out = ["plugin.party.broken", "plugin.party.fine"].map(String::from);
        assert_eq!(
            declarable(offered),
            (vec![body.clone(), fine], left_out.to_vec())
        );
        let tools = (0..w::DeviceHello::MAX_CAPABILITIES)
            .map(|index| named(format!("plugin.party.{index}")));
        let (declared, left_out) = declarable(std::iter::once(body.clone()).chain(tools).collect());
        assert_eq!(declared[0], body);
        assert_eq!(left_out.len(), 1);
    }
}
