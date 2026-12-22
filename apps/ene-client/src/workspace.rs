//! The workspace folder the desktop offers the model.
//!
//! The tools themselves are one table in `ene_workspace`, approved and run by
//! the host. This module publishes that table as the components of this
//! device, binds every call to the folder it was offered for, runs it, and
//! turns the one picture a read may return into a frame for the host.

use anyhow::{Context as _, Result, bail};
use ene_rpc as w;
use ene_workspace::tools::{Subject, Tool};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// The prefix of every workspace capability this device declares.
pub(crate) const PREFIX: &str = "work.";
/// The heading the folder's tools are listed under.
const SOURCE: &str = "作業フォルダー";

pub(crate) struct Workspace {
    inner: Arc<ene_workspace::Workspace>,
    binding: String,
}

/// What a workspace call returned: what the model reads, and the one picture a
/// read may carry.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) metadata: Value,
    pub(crate) frame: Option<w::ScreenFrame>,
}

impl Workspace {
    pub(crate) fn probe(configured: Option<&Path>) -> Option<Self> {
        let root = match configured {
            Some(path) => path.to_owned(),
            None => match std::env::var_os("ENE_DESKTOP_WORKSPACE") {
                Some(path) => PathBuf::from(path),
                None => directories::UserDirs::new()?.desktop_dir()?.to_owned(),
            },
        };
        Self::open(&root).ok()
    }

    pub(crate) fn open(root: &Path) -> Result<Self> {
        let inner = Arc::new(ene_workspace::Workspace::open(root)?);
        let binding = hex::encode(Sha256::digest(inner.path().as_os_str().as_encoded_bytes()));
        Ok(Self { inner, binding })
    }

    pub(crate) fn path(&self) -> &Path {
        self.inner.path()
    }

    /// The capabilities this folder offers, one per tool, each declaring the
    /// argument its call acts on inside the schema that carries the binding.
    pub(crate) fn specs(&self) -> Vec<w::Capability> {
        ene_workspace::tools::tools()
            .iter()
            .map(|tool| self.spec(tool))
            .collect()
    }

    fn spec(&self, tool: &Tool) -> w::Capability {
        let mut schema = (tool.schema)();
        // The call must name this folder as well as whatever the tool requires,
        // so a host that offered it for another one can never be answered here.
        schema["properties"]["workspace"] = json!({
            "type": "string",
            "const": self.binding,
            "description": "Copy the selected workspace identifier exactly.",
        });
        let mut required = schema["required"].as_array().cloned().unwrap_or_default();
        required.insert(0, json!("workspace"));
        schema["required"] = json!(required);
        schema["additionalProperties"] = json!(false);
        w::Capability {
            name: format!("{PREFIX}{}", tool.name),
            title: tool.title.into(),
            source: SOURCE.into(),
            schema_json: schema.to_string(),
            description: tool.description.into(),
            read_only: tool.read_only,
            // A command is approved each time, so it is never granted unasked.
            default_granted: tool.subject != Subject::Command,
            subjects: vec![w::CapabilitySubject {
                argument: tool.subject.argument().into(),
                kind: match tool.subject {
                    Subject::Path => w::SubjectKind::Path,
                    Subject::Command => w::SubjectKind::Command,
                }
                .into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Runs one capability the host approved, refusing a call bound to another
    /// folder and returning a picture as the frame the host reads.
    pub(crate) async fn run(self: Arc<Self>, capability: &str, input: Value) -> Result<Output> {
        let name = capability
            .strip_prefix(PREFIX)
            .context("unknown workspace tool")?;
        let tool = ene_workspace::tools::tool(name).context("unknown workspace tool")?;
        let Value::Object(mut arguments) = input else {
            bail!("invalid workspace tool arguments");
        };
        match arguments.remove("workspace") {
            Some(Value::String(binding)) if binding == self.binding => {}
            _ => bail!("the workspace has changed"),
        }
        let output = ene_workspace::tools::run(&self.inner, tool, Value::Object(arguments)).await?;
        Ok(Output {
            metadata: output.metadata,
            frame: output.image.map(|image| w::ScreenFrame {
                id: crate::network::id(),
                jpeg: image.jpeg,
                width: image.width,
                height: image.height,
                ..Default::default()
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every capability the descriptor declares names the argument its call acts
    /// on inside a schema that binds it to this folder, and a call bound to
    /// another folder is refused.
    #[tokio::test]
    async fn a_call_is_bound_to_the_folder_it_was_offered_for() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(Workspace::open(directory.path())?);
        let specs = workspace.specs();
        for (spec, tool) in specs.iter().zip(ene_workspace::tools::tools()) {
            assert_eq!(spec.name, format!("{PREFIX}{}", tool.name));
            assert_eq!(spec.read_only, tool.read_only);
            assert_eq!(spec.subjects.len(), 1);
            let subject = &spec.subjects[0];
            assert_eq!(subject.argument, tool.subject.argument());
            assert_eq!(
                subject.kind.as_known(),
                Some(match tool.subject {
                    Subject::Path => w::SubjectKind::Path,
                    Subject::Command => w::SubjectKind::Command,
                })
            );
            let schema: Value = serde_json::from_str(&spec.schema_json)?;
            assert_eq!(
                schema["properties"]["workspace"]["const"],
                workspace.binding
            );
            assert_eq!(schema["additionalProperties"], false);
            assert!(
                schema["properties"].get(&subject.argument).is_some(),
                "{} names an argument its schema has",
                spec.name
            );
        }
        let refused = workspace
            .clone()
            .run(
                &specs[0].name,
                json!({"workspace": "not-this-folder", "path": "notes.txt"}),
            )
            .await;
        assert_eq!(
            refused.map(|_| ()).unwrap_err().to_string(),
            "the workspace has changed"
        );
        Ok(())
    }
}
