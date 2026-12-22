use crate::{
    actor::{Actor, id},
    error::invalid,
    model::check_endpoint,
    store,
};
use anyhow::Result;
use ene_rpc as w;

mod companion;
pub(crate) mod credential;
pub(crate) mod providers;
mod storage;

pub(crate) use storage::{
    dismissal, dismissed, identifier, rule_id, save, save_setting, staged, undismiss,
};

pub(crate) async fn policy_rules(
    db: &mut sqlx::SqliteConnection,
) -> Result<(w::Policy, Vec<w::Rule>)> {
    Ok((
        store::get(db, "policy", "owner").await?.unwrap_or_default(),
        store::list(db, "rule").await?,
    ))
}

impl Actor {
    pub(crate) async fn settings(&self) -> Result<w::Settings> {
        let mut db = self.db.acquire().await?;
        let connections: Vec<w::Connection> = store::list(&mut db, "connection").await?;
        let mut last_checks: Vec<w::ProbeResult> = store::list(&mut db, "probe").await?;
        last_checks.retain(|probe| {
            connections.iter().any(|connection| {
                connection.id == probe.connection_id
                    && connection.revision == probe.connection_revision
            })
        });
        let (policy, rules) = policy_rules(&mut db).await?;
        let plugins = crate::plugins::installed(&self.db, &self.state).await?;
        Ok(w::Settings {
            connections,
            last_checks,
            policy: Some(policy).into(),
            rules,
            plugins: plugins
                .iter()
                .map(crate::plugins::Installed::wire)
                .collect(),
            resource_level: self.models.local.level_name().into(),
            ..Default::default()
        })
    }

    /// Saves a companion whole. A write based on an older revision is
    /// refused, so two editors never silently undo each other.
    pub(crate) async fn put_companion(&mut self, request: w::Companion) -> Result<w::Companion> {
        let mut value = request;
        if value.id.is_empty() {
            value.id = id();
        }
        identifier(&value.id)?;
        companion::validate(&value)?;
        let mut db = self.db.acquire().await?;
        let mut roles = std::collections::HashSet::new();
        for model in &value.models {
            if model.model.is_empty()
                || !roles.insert(model.role)
                || model
                    .role
                    .as_known()
                    .is_none_or(|role| role == w::model_selection::Role::Unspecified)
            {
                return Err(crate::error::reject(ene_rpc::ErrorReason::ModelRequired));
            }
            let connection =
                store::get::<w::Connection>(&mut db, "connection", &model.connection_id)
                    .await?
                    .ok_or_else(|| crate::error::reject(ene_rpc::ErrorReason::ProviderNotFound))?;
            validate_params(&self.models.catalog, &connection, model)?;
        }
        drop(db);
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        store::put_setting(&mut tx, &mut value).await?;
        // A bundled companion saved again with its own id is the person's own.
        undismiss(&mut tx, "companion", &value.id).await?;
        tx.commit().await?;
        self.announce_snapshot().await?;
        Ok(value)
    }

    pub(crate) async fn put_connection(&mut self, request: w::Connection) -> Result<w::Connection> {
        let mut value = request;
        if value.id.is_empty() {
            value.id = id();
        }
        identifier(&value.id)?;
        if value.name.trim().is_empty() {
            return Err(crate::error::reject(ene_rpc::ErrorReason::NameRequired));
        }
        normalized(&mut value);
        check_kind(&value)?;
        let mut db = self.db.acquire().await?;
        crate::mcp::validate_scope(&value).map_err(|_| invalid("invalid MCP tool scope"))?;
        crate::mcp::validate_fields(&value)?;
        let rebind = providers::retain_credential(&mut db, &mut value).await?;
        if !value.options_json.is_empty()
            && !serde_json::from_str::<serde_json::Value>(&value.options_json)
                .is_ok_and(|options| options.is_object())
        {
            return Err(crate::error::reject(ene_rpc::ErrorReason::OptionsNotObject));
        }
        crate::model::route(&value)?;
        let stored = store::get::<w::Connection>(&mut db, "connection", &value.id).await?;
        let moved = stored.is_some_and(|stored| destination(&stored) != destination(&value));
        if moved {
            value.trust_read_only = false;
        }
        drop(db);
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        store::put_setting(&mut tx, &mut value).await?;
        if rebind {
            sqlx::query("UPDATE credentials SET destination=? WHERE connection_id=?")
                .bind(crate::model::receiver(&value)?)
                .bind(&value.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        // The connection's key and its revision both may have changed.
        self.models.forget_credential(&value.id);
        self.models.mcp.evict(&value.id).await;
        if moved {
            crate::approval::revoke(self, &receivers(&value.id), false).await?;
        }
        Ok(value)
    }

    pub(crate) async fn put_policy(&mut self, request: w::Policy) -> Result<w::Policy> {
        let mut value = request;
        if value.text.len() > 12_000 {
            return Err(invalid("policy exceeds size limit"));
        }
        let mut db = self.db.acquire().await?;
        let previous: Option<w::Policy> = store::get(&mut db, "policy", "owner").await?;
        if previous.map_or(0, |policy| policy.revision) != value.revision {
            return Err(crate::error::reject(ene_rpc::ErrorReason::ChangedElsewhere));
        }
        value.revision += 1;
        drop(db);
        save(&self.db, "policy", "owner", value).await
    }

    pub(crate) async fn put_rule(&mut self, request: w::Rule) -> Result<w::Rule> {
        let mut value = request;
        value.operation = value.operation.trim().to_owned();
        value.pattern = value.pattern.trim().to_owned();
        if value.operation.is_empty()
            || value.operation.len() > 128
            || value.operation.contains(char::is_whitespace)
            || value.pattern.len() > 256
            || !ene_core::policy::valid_pattern(&value.pattern)
            || value.receiver.len() > 256
            || value.arguments_json.len() > 64 * 1024
            || !(value.arguments_json.is_empty()
                || serde_json::from_str::<serde_json::Value>(&value.arguments_json)
                    .is_ok_and(|arguments| arguments.is_object()))
        {
            return Err(crate::error::reject(ene_rpc::ErrorReason::InvalidRule));
        }
        if value
            .effect
            .as_known()
            .is_none_or(|effect| effect == w::RuleEffect::Unspecified)
        {
            return Err(invalid("rule decision required"));
        }
        let rule_id = rule_id(&value)?;
        if !value.id.is_empty() && value.id != rule_id {
            return Err(invalid("rule scope differs from its ID"));
        }
        value.id = rule_id;
        save_setting(&self.db, value).await
    }

    /// Deletes a companion: refused while it is talking or working, then its
    /// record and everything it alone owns, and what it was doing. A bundled
    /// companion stays deleted.
    pub(crate) async fn delete_companion(&mut self, request: w::Id) -> Result<w::Empty> {
        if self.conversations.turns.contains_key(&request.id) {
            return Err(crate::error::reject(ene_rpc::ErrorReason::CompanionTalking));
        }
        if self
            .work
            .values()
            .any(|work| work.session.companion_id == request.id)
        {
            return Err(crate::error::reject(ene_rpc::ErrorReason::CompanionWorking));
        }
        let mut tx = self.db.begin().await?;
        storage::delete_bundled(&mut tx, &self.bundled_ids, "companion", &request.id).await?;
        storage::forget_companion(&mut tx, &request.id).await?;
        tx.commit().await?;
        crate::voice::stop_speech(self, &request.id);
        crate::character::reactions::cancel_character_event(self, &request.id);
        self.activations.remove(request.id.as_str());
        // A reflection still on its way finds its companion gone.
        self.conversations.reflecting.remove(&request.id);
        self.conversations.unanswered.remove(&request.id);
        self.talked.remove(&request.id);
        self.work
            .retain(|_, work| work.session.companion_id != request.id);
        self.announce_snapshot().await?;
        Ok(w::Empty::default())
    }

    /// Deletes a connection: its record, its probe history and its credential,
    /// then forgets the credential, evicts its MCP tools, revokes the
    /// approvals its receivers held and cleans out its keychain slot.
    pub(crate) async fn delete_connection(&mut self, request: w::Id) -> Result<w::Empty> {
        let mut tx = self.db.begin().await?;
        store::delete(&mut tx, "connection", &request.id).await?;
        sqlx::query("DELETE FROM records WHERE kind='probe' AND id=?")
            .bind(&request.id)
            .execute(&mut *tx)
            .await?;
        let retired = sqlx::query_scalar::<_, String>(
            "DELETE FROM credentials WHERE connection_id=? RETURNING slot",
        )
        .bind(&request.id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        self.models.forget_credential(&request.id);
        self.models.mcp.evict(&request.id).await;
        crate::approval::revoke(self, &receivers(&request.id), true).await?;
        if let Some(slot) = retired {
            let models = self.models.clone();
            self.jobs.spawn(async move {
                if models.write_credential(slot, None).await.is_err() {
                    tracing::warn!("retired credential could not be removed from keychain");
                }
            });
        }
        Ok(w::Empty::default())
    }

    /// Deletes a character: its record, which a bundled one stays deleted
    /// under, then announces the new settings.
    pub(crate) async fn delete_character(&mut self, request: w::Id) -> Result<w::Empty> {
        let mut tx = self.db.begin().await?;
        storage::delete_bundled(&mut tx, &self.bundled_ids, "character", &request.id).await?;
        tx.commit().await?;
        self.announce_snapshot().await?;
        Ok(w::Empty::default())
    }

    /// Deletes a rule: its record.
    pub(crate) async fn delete_rule(&mut self, request: w::Id) -> Result<w::Empty> {
        let mut db = self.db.acquire().await?;
        store::delete(&mut db, "rule", &request.id).await?;
        Ok(w::Empty::default())
    }
}

/// Where a connection sends what it is asked: everything but its name, its
/// switches, the tools it offers and how its key is kept. A change here makes
/// what was allowed for it ask again.
fn destination(connection: &w::Connection) -> w::Connection {
    w::Connection {
        name: String::new(),
        revision: 0,
        enabled: false,
        credential_configured: false,
        mcp_tools: Default::default(),
        trust_read_only: false,
        ..connection.clone()
    }
}

/// The receivers a connection's tools and agent are approved as.
pub(crate) fn receivers(connection: &str) -> [String; 2] {
    [format!("mcp/{connection}"), format!("agent/{connection}")]
}

/// Refuses settings that cannot be read and an effort the model does not offer.
///
/// A model the host's catalog does not know is answered from its provider's
/// table, so only a level the provider itself rules out is refused here.
fn validate_params(
    catalog: &crate::model::catalog::ModelCatalog,
    connection: &w::Connection,
    model: &w::ModelSelection,
) -> Result<()> {
    let params =
        w::ModelParams::parse(&model.params_json).map_err(|_| invalid("invalid model settings"))?;
    let effort = params.effort();
    if effort == w::ReasoningEffort::Unspecified
        || catalog
            .reasoning_levels(connection, &model.model)
            .contains(&effort)
    {
        return Ok(());
    }
    Err(invalid("model does not offer that reasoning effort"))
}

pub(crate) fn validate_profile(profile: &w::Profile) -> Result<()> {
    if serde_json::to_vec(profile)?.len() > 16_000 {
        return Err(crate::error::reject(ene_rpc::ErrorReason::ProfileTooLarge));
    }
    Ok(())
}

/// A model connection with an endpoint and no service picked names no adapter:
/// the client sends it empty and the host stores it as the compatible one.
fn normalized(value: &mut w::Connection) {
    if value.kind.as_known() == Some(w::ProviderKind::Model)
        && value.adapter.is_empty()
        && !value.endpoint.is_empty()
    {
        value.adapter = crate::model::adapters::COMPATIBLE.name.into();
    }
}

/// Checks the fields a connection's kind needs, including that a plugin
/// connection's endpoint is one its package may reach, so a wrong URL is
/// reported when it is saved rather than on first use.
fn check_kind(value: &w::Connection) -> Result<()> {
    use crate::model::adapters::{Adapter, Spoken};
    let spoken = Adapter::parse(&value.adapter).map(|adapter| adapter.spoken);
    match (value.kind.as_known(), spoken) {
        (Some(w::ProviderKind::McpHttp), _) => check_endpoint(&value.endpoint).map(drop),
        (Some(w::ProviderKind::Model), Some(Spoken::Plugin)) => {
            if value.plugin_id.is_empty() || value.provider.is_empty() {
                return Err(crate::error::reject(
                    ene_rpc::ErrorReason::IncompleteConnection,
                ));
            }
            if value.endpoint.is_empty() {
                return Ok(());
            }
            check_endpoint(&value.endpoint).map(drop)
        }
        (Some(w::ProviderKind::Model), Some(Spoken::Local)) => {
            if value.endpoint == crate::local::ENDPOINT {
                Ok(())
            } else {
                Err(invalid("a local connection keeps its managed endpoint"))
            }
        }
        (Some(w::ProviderKind::Model), Some(_)) => check_endpoint(&value.endpoint).map(drop),
        (Some(w::ProviderKind::McpStdio | w::ProviderKind::Agent), _)
            if !value.command.trim().is_empty() =>
        {
            Ok(())
        }
        _ => Err(crate::error::reject(
            ene_rpc::ErrorReason::IncompleteConnection,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client sends an empty adapter for a Model connection that has an
    /// endpoint and no service picked: the host stores the compatible one.
    #[test]
    fn a_model_url_with_no_service_is_saved_as_a_compatible_server() {
        let mut connection = w::Connection {
            kind: w::ProviderKind::Model.into(),
            endpoint: "https://harbor.example/v1".into(),
            ..Default::default()
        };
        normalized(&mut connection);
        assert_eq!(connection.adapter, crate::model::adapters::COMPATIBLE.name);
        // A picked service keeps its adapter, and a URL-less connection keeps
        // its empty one, which check_kind then refuses.
        let mut named = w::Connection {
            adapter: "openai".into(),
            ..connection
        };
        normalized(&mut named);
        assert_eq!(named.adapter, "openai");
        let mut empty = w::Connection {
            kind: w::ProviderKind::Model.into(),
            endpoint: String::new(),
            ..Default::default()
        };
        normalized(&mut empty);
        assert_eq!(empty.adapter, "");
    }
}
