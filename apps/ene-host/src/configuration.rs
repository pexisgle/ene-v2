use crate::{
    actor::{Actor, id},
    error::{conflict, invalid, missing},
    model::check_endpoint,
    store,
};
use anyhow::Result;
use ene_rpc as w;

mod companion;
pub(crate) mod credential;
pub(crate) mod providers;
mod storage;

pub(crate) use storage::{identifier, rule_id, save, save_setting, staged};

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
        Ok(w::Settings {
            connections,
            last_checks,
            policy: Some(policy).into(),
            rules,
            plugins: crate::plugins::sync(&self.db, &self.state).await?,
            ..Default::default()
        })
    }

    pub(crate) async fn put_character(
        &mut self,
        request: w::CharacterChange,
    ) -> Result<w::Character> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_character", &request))?;
        let mut value = request
            .character
            .into_option()
            .ok_or_else(|| invalid("character required"))?;
        let profile = value
            .profile
            .as_option()
            .ok_or_else(|| invalid("profile required"))?;
        validate_profile(profile)?;
        if value.id.is_empty() {
            value.id = id();
        }
        identifier(&value.id)?;
        let saved = save_setting(&self.db, key, &hash, value).await?;
        self.announce_snapshot().await?;
        Ok(saved)
    }

    pub(crate) async fn put_companion(
        &mut self,
        request: w::CompanionChange,
    ) -> Result<w::Companion> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_companion", &request))?;
        let mut value = request
            .companion
            .into_option()
            .ok_or_else(|| invalid("companion required"))?;
        if value.id.is_empty() {
            value.id = id();
        }
        identifier(&value.id)?;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        let character = store::get::<w::Character>(&mut db, "character", &value.character_id)
            .await?
            .ok_or_else(|| missing("character not found"))?;
        if value.name.trim().is_empty() {
            value.name = character.profile.name.clone();
        }
        if key.revision > 0
            && (!value.avatar_override.is_set() || !value.voice_override.is_set())
            && let Some(previous) =
                store::get::<w::Companion>(&mut db, "companion", &value.id).await?
        {
            if !value.avatar_override.is_set() {
                value.avatar_override = previous.avatar_override;
            }
            if !value.voice_override.is_set() {
                value.voice_override = previous.voice_override;
            }
        }
        companion::validate_overrides(&value)?;
        let mut roles = std::collections::HashSet::new();
        for model in &value.models {
            if model.model.is_empty()
                || !roles.insert(model.role)
                || model
                    .role
                    .as_known()
                    .is_none_or(|role| role == w::model_selection::Role::Unspecified)
            {
                return Err(invalid("model role must be assigned once"));
            }
            if store::get::<w::Connection>(&mut db, "connection", &model.connection_id)
                .await?
                .is_none()
            {
                return Err(missing("provider not found"));
            }
        }
        drop(db);
        let saved = save_setting(&self.db, key, &hash, value).await?;
        self.announce_snapshot().await?;
        Ok(saved)
    }

    pub(crate) async fn put_connection(
        &mut self,
        request: w::ConnectionChange,
    ) -> Result<w::Connection> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_connection", &request))?;
        let mut value = request
            .connection
            .into_option()
            .ok_or_else(|| invalid("provider required"))?;
        if value.id.is_empty() {
            value.id = id();
        }
        identifier(&value.id)?;
        if value.name.trim().is_empty() {
            return Err(invalid("provider name required"));
        }
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        drop(db);
        check_kind(&value)?;
        let mut db = self.db.acquire().await?;
        crate::mcp::validate_scope(&value).map_err(|_| invalid("invalid MCP tool scope"))?;
        crate::mcp::validate_fields(&value)?;
        let rebind = providers::retain_credential(&mut db, &mut value).await?;
        if !value.options_json.is_empty()
            && !serde_json::from_str::<serde_json::Value>(&value.options_json)
                .is_ok_and(|options| options.is_object())
        {
            return Err(invalid("provider options must be a JSON object"));
        }
        drop(db);
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        if value.kind == w::ProviderKind::Search && value.enabled {
            for mut other in store::list::<w::Connection>(&mut tx, "connection").await? {
                if other.id != value.id && other.enabled && other.kind == w::ProviderKind::Search {
                    let previous = other.revision;
                    other.enabled = false;
                    store::put_setting(&mut tx, previous, &mut other).await?;
                }
            }
        }
        store::put_setting(&mut tx, key.revision, &mut value).await?;
        if rebind {
            sqlx::query("UPDATE credentials SET destination=? WHERE connection_id=?")
                .bind(crate::model::receiver(&value)?)
                .bind(&value.id)
                .execute(&mut *tx)
                .await?;
        }
        store::acknowledge(&mut tx, &key.request_key, &hash, &value).await?;
        tx.commit().await?;
        self.models.mcp.evict(&value.id).await;
        Ok(value)
    }

    pub(crate) async fn put_policy(&mut self, request: w::PolicyChange) -> Result<w::Policy> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_policy", &request))?;
        let mut value = request
            .policy
            .into_option()
            .ok_or_else(|| invalid("policy required"))?;
        if value.text.len() > 12_000 {
            return Err(invalid("policy exceeds size limit"));
        }
        value.revision = key.revision + 1;
        save(&self.db, "policy", key, "owner", &hash, value).await
    }

    pub(crate) async fn put_rule(&mut self, request: w::RuleChange) -> Result<w::Rule> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_rule", &request))?;
        let mut value = request
            .rule
            .into_option()
            .ok_or_else(|| invalid("rule required"))?;
        value.operation = value.operation.trim().to_owned();
        value.pattern = value.pattern.trim().to_owned();
        if value.operation.is_empty()
            || value.operation.len() > 128
            || value.operation.contains(char::is_whitespace)
            || value.pattern.len() > 256
            || !ene_core::policy::valid_pattern(&value.pattern)
        {
            return Err(invalid("valid rule operation and pattern required"));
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
        save_setting(&self.db, key, &hash, value).await
    }

    pub(crate) async fn delete_record(
        &mut self,
        kind: &'static str,
        request: w::DeleteRequest,
    ) -> Result<w::Empty> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("delete", kind, &request))?;
        let mut tx = self.db.begin().await?;
        if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        storage::validate_delete(self, &mut tx, kind, &request.id).await?;
        store::delete(&mut tx, kind, &request.id, key.revision).await?;
        if kind == "companion" {
            sqlx::query("DELETE FROM schedules WHERE companion_id=?")
                .bind(&request.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM records WHERE kind='activation' AND id=?")
                .bind(&request.id)
                .execute(&mut *tx)
                .await?;
        }
        let retired = storage::retire_connection(&mut tx, kind, &request.id).await?;
        let response = w::Empty::default();
        store::acknowledge(&mut tx, &key.request_key, &hash, &response).await?;
        tx.commit().await?;
        match kind {
            "connection" => self.models.mcp.evict(&request.id).await,
            "character" => self.announce_snapshot().await?,
            "companion" => {
                crate::voice::stop_speech(self, &request.id);
                crate::character::reactions::cancel_character_event(self, &request.id);
                self.activations.remove(request.id.as_str());
                self.observations.remove(&request.id);
                self.announce_snapshot().await?;
            }
            _ => {}
        }
        if let Some(slot) = retired {
            let models = self.models.clone();
            self.jobs.spawn(async move {
                if models.write_credential(slot, None).await.is_err() {
                    tracing::warn!("retired credential could not be removed from keychain");
                }
            });
        }
        Ok(response)
    }
}

pub(crate) fn validate_profile(profile: &w::Profile) -> Result<()> {
    if profile.name.trim().is_empty() || serde_json::to_vec(profile)?.len() > 16_000 {
        return Err(invalid("profile must have a name and fit within 16 KiB"));
    }
    Ok(())
}

/// Checks the fields a connection's kind needs, including that a plugin
/// connection's endpoint is one its package may reach, so a wrong URL is
/// reported when it is saved rather than on first use.
fn check_kind(value: &w::Connection) -> Result<()> {
    match value.kind.as_known() {
        Some(w::ProviderKind::McpHttp) => check_endpoint(&value.endpoint).map(drop),
        Some(w::ProviderKind::Search) => {
            crate::web_search::Adapter::parse(&value.adapter)?;
            check_endpoint(&value.endpoint).map(drop)
        }
        Some(w::ProviderKind::Model) if value.adapter == "plugin" => {
            if value.plugin_id.is_empty() || value.provider.is_empty() {
                return Err(invalid(
                    "a plugin provider needs its plugin and provider id",
                ));
            }
            if value.endpoint.is_empty() {
                return Ok(());
            }
            check_endpoint(&value.endpoint).map(drop)
        }
        Some(w::ProviderKind::Model) if crate::model::presets::is_adapter(&value.adapter) => {
            check_endpoint(&value.endpoint).map(drop)
        }
        Some(w::ProviderKind::McpStdio | w::ProviderKind::Agent)
            if !value.command.trim().is_empty() =>
        {
            Ok(())
        }
        _ => Err(invalid("unsupported provider configuration")),
    }
}
