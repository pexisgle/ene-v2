use crate::{
    actor::Host,
    approval::Operation,
    error::{conflict, denied},
    model::truncate,
    plugins::runtime::{
        Package,
        instance::{Instance, Services},
    },
    plugins::{PluginServices, host_entrypoints, load_registered},
    store,
};
use anyhow::{Result, ensure};
use ene_core::policy::{Action, Effect, Target};
use ene_plugin::{Event, Extension, PluginToolDefinition, ToolInvokeRequest, ToolInvokeResult};
use ene_rpc::Plugin;
use rig_core::{completion::ToolDefinition, message::ToolName};
use serde_json::{Map, Value};
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) struct PluginTool {
    plugin: Plugin,
    package: Package,
    entrypoint: String,
    definition: PluginToolDefinition,
    db: SqlitePool,
}

pub(crate) async fn list_tools(host: &Host, cancel: &CancellationToken) -> Result<Vec<PluginTool>> {
    let (plugins, db) = host
        .call(|actor| {
            Box::pin(async {
                let mut db = actor.db.acquire().await?;
                let plugins = store::list::<Plugin>(&mut db, "plugin").await?;
                Ok((plugins, actor.db.clone()))
            })
        })
        .await?;
    let mut tools = Vec::new();
    for plugin in plugins.into_iter().filter(|plugin| plugin.enabled).take(12) {
        let Some(package) = load_registered(&db, &plugin).await? else {
            continue;
        };
        let services = PluginServices::new(plugin.id.clone(), db.clone());
        for entry in host_entrypoints(&package, Extension::Tool) {
            let result = invoke(
                &package,
                &entry.id,
                ene_plugin::Operation::ListTools,
                services.clone(),
                cancel,
            )
            .await;
            let Ok(Ok(definitions)) =
                result.map(|(reply, _)| serde_json::from_value::<Vec<PluginToolDefinition>>(reply))
            else {
                tracing::warn!(plugin_id = %plugin.id, entrypoint = %entry.id, "plugin tool listing failed");
                continue;
            };
            for definition in definitions.into_iter().take(24) {
                if !definition.parameters.is_object()
                    || serde_json::to_vec(&definition.parameters)?.len() > 12_000
                {
                    continue;
                }
                tools.push(PluginTool {
                    package: package.clone(),
                    entrypoint: entry.id.clone(),
                    plugin: plugin.clone(),
                    definition,
                    db: db.clone(),
                });
            }
        }
    }
    Ok(tools)
}

impl PluginTool {
    pub(crate) fn definition(&self, alias: &str) -> Result<ToolDefinition> {
        Ok(ToolDefinition::new(
            ToolName::new(alias)?,
            format!(
                "{}: {}",
                truncate(&self.definition.name, 100),
                truncate(&self.definition.description, 600)
            ),
            self.definition.parameters.clone(),
        ))
    }

    pub(crate) async fn call(
        &self,
        host: &Host,
        operation: &Operation,
        arguments: Map<String, Value>,
    ) -> Result<String> {
        ensure!(
            jsonschema::is_valid(
                &self.definition.parameters,
                &Value::Object(arguments.clone())
            ),
            "plugin arguments do not match schema"
        );
        let action = Action::new(
            Target {
                receiver: format!("plugin/{}/{}", self.plugin.id, self.entrypoint),
                revision: store::fingerprint(&(
                    &self.plugin.package_digest,
                    self.plugin.revision,
                    &self.definition,
                ))?,
                operation: self.definition.name.clone(),
                effect: if self.definition.read_only {
                    Effect::Read
                } else {
                    Effect::Execute
                },
                device: None,
            },
            arguments,
        )?;
        crate::plugins::observe_tool(host, operation, &self.definition.name, None).await;
        let outcome = self.exchange(host, operation, action).await;
        // The finish is reported whatever the call did, so a plugin sees every
        // start it was told about paired with an outcome.
        crate::plugins::observe_tool(
            host,
            operation,
            &self.definition.name,
            Some(outcome.is_err()),
        )
        .await;
        outcome
    }

    /// Approves and performs the invocation whose pre-tool hook already ran.
    async fn exchange(&self, host: &Host, operation: &Operation, action: Action) -> Result<String> {
        let authorization = host.authorize(operation, action.clone()).await?;
        let plugin = self.plugin.clone();
        let candidate = action.clone();
        let scope = operation.clone();
        host.call(move |actor| {
            Box::pin(async move {
                authorization.verify(actor, &scope, &candidate)?;
                let mut db = actor.db.acquire().await?;
                let current: Option<Plugin> = store::get(&mut db, "plugin", &plugin.id).await?;
                if !current.is_some_and(|current| {
                    current.enabled
                        && current.revision == plugin.revision
                        && current.package_digest == plugin.package_digest
                }) {
                    return Err(conflict("plugin changed before invocation"));
                }
                Ok(())
            })
        })
        .await?;
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        let (value, _) = invoke(
            &self.package,
            &self.entrypoint,
            ene_plugin::Operation::InvokeTool {
                request: ToolInvokeRequest {
                    name: self.definition.name.clone(),
                    arguments: action.arguments().clone().into(),
                },
            },
            PluginServices::new(self.plugin.id.clone(), self.db.clone()),
            &operation.cancel,
        )
        .await?;
        let result: ToolInvokeResult = serde_json::from_value(value)?;
        ensure!(
            !result.is_error,
            "plugin reported an unsuccessful operation"
        );
        Ok(serde_json::to_string(&result.output)?)
    }
}

pub(crate) async fn invoke(
    package: &Package,
    entrypoint: &str,
    operation: ene_plugin::Operation,
    services: Arc<dyn Services>,
    cancel: &CancellationToken,
) -> Result<(Value, Vec<Event>)> {
    let mut instance = Instance::load(package.clone(), entrypoint.to_owned(), cancel).await?;
    let (send, mut events) = mpsc::channel(16);
    let call = instance.invoke(operation, services, send, cancel);
    let receive = async {
        let mut values = Vec::new();
        while let Some(event) = events.recv().await {
            values.push(event);
        }
        values
    };
    let (result, events) = tokio::join!(call, receive);
    Ok((result?, events))
}
