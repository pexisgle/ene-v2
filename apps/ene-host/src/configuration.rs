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
            plugins: store::list(&mut db, "plugin").await?,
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
        match value.kind.as_known() {
            Some(
                w::ProviderKind::OpenaiCompatible
                | w::ProviderKind::McpHttp
                | w::ProviderKind::Voicevox,
            ) => {
                check_endpoint(&value.endpoint)?;
            }
            Some(w::ProviderKind::Search) => {
                crate::web_search::Adapter::parse(&value.adapter)?;
                check_endpoint(&value.endpoint)?;
            }
            Some(w::ProviderKind::Native) => {
                if value.adapter == ene_domain::agent_platform::ADAPTER {
                    crate::model::agent_platform::publisher(&value)?;
                } else {
                    crate::model::native_provider(&value.adapter)?;
                    check_endpoint(&value.endpoint)?;
                }
            }
            Some(w::ProviderKind::Plugin)
                if !value.plugin_id.is_empty() && !value.entrypoint.is_empty() =>
            {
                if !value.endpoint.is_empty() {
                    check_endpoint(&value.endpoint)?;
                }
            }
            Some(w::ProviderKind::McpStdio) if !value.command.trim().is_empty() => {}
            _ => return Err(invalid("unsupported provider configuration")),
        }
        crate::mcp::validate_scope(&value).map_err(|_| invalid("invalid MCP tool scope"))?;
        crate::mcp::validate_fields(&value)?;
        let old = store::get::<w::Connection>(&mut db, "connection", &value.id).await?;
        let changed_receiver = old.as_ref().is_some_and(|old| {
            crate::model::receiver(old)
                .ok()
                .zip(crate::model::receiver(&value).ok())
                .is_none_or(|(before, after)| before != after)
        });
        value.credential_configured = old
            .as_ref()
            .is_some_and(|old| old.credential_configured && !changed_receiver);
        if changed_receiver
            && old
                .as_ref()
                .is_some_and(|old| old.credential_env == value.credential_env)
        {
            value.credential_env = None;
        }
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
        let mut ids = std::collections::HashSet::new();
        if value.entries.len() > 100
            || value.entries.iter().any(|entry| {
                uuid::Uuid::parse_str(&entry.id).is_err()
                    || entry.text.trim().is_empty()
                    || !ids.insert(&entry.id)
            })
            || value
                .text
                .len()
                .saturating_add(value.entries.iter().map(|entry| entry.text.len()).sum())
                > 12_000
            || value.always_confirm.len() > 100
        {
            return Err(invalid("policy exceeds size limit"));
        }
        value.revision = key.revision + 1;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        drop(db);
        let saved = save(&self.db, "policy", key, "owner", &hash, value).await?;
        self.authorization_changed().await?;
        Ok(saved)
    }

    pub(crate) async fn put_rule(&mut self, request: w::RuleChange) -> Result<w::Rule> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_rule", &request))?;
        let mut value = request
            .rule
            .into_option()
            .ok_or_else(|| invalid("rule required"))?;
        let operation = value.operation.trim().to_owned();
        if operation.is_empty() || operation.len() > 128 || operation.contains(char::is_whitespace)
        {
            return Err(invalid("valid rule operation pattern required"));
        }
        value.operation = operation;
        value.pattern = value.pattern.trim().to_owned();
        if value.pattern.len() > 256 {
            return Err(invalid("rule pattern exceeds limit"));
        }
        value.effect = value.effect.trim().to_ascii_lowercase();
        crate::approval::parse_effect(&value.effect)?;
        value.receiver = value.receiver.trim().to_owned();
        if value.receiver.len() > 256 {
            return Err(invalid("rule receiver exceeds limit"));
        }
        value.digest.make_ascii_lowercase();
        if !value.digest.is_empty()
            && (value.digest.len() != 64 || !value.digest.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(invalid("invalid rule binding digest"));
        }
        if value
            .effect_mode
            .as_known()
            .is_none_or(|mode| mode == w::RuleEffect::Unspecified)
        {
            return Err(invalid("rule decision required"));
        }
        let rule_id = rule_id(&value)?;
        if !value.id.is_empty() && value.id != rule_id {
            return Err(invalid("rule scope differs from its ID"));
        }
        value.id = rule_id;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        store::put_setting(&mut tx, key.revision, &mut value).await?;
        store::acknowledge(&mut tx, &key.request_key, &hash, &value).await?;
        tx.commit().await?;
        self.authorization_changed().await?;
        Ok(value)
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
        let plugin_path = storage::validate_delete(self, &mut tx, kind, &request.id).await?;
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
        if let Some(path) = plugin_path {
            let state = self.state.clone();
            self.jobs
                .spawn_blocking(move || crate::plugins::retire(&state, &path));
        }
        match kind {
            "connection" => self.models.mcp.evict(&request.id).await,
            "rule" => self.authorization_changed().await?,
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
