//! What a person configures for every companion: the models that serve the host,
//! the policy and its rules, and what each must hold before it is saved.

use crate::{
    actor::Actor,
    error::{Reason, invalid, reject},
    model::Models,
    store,
};
use anyhow::Result;
use ene_rpc::{self as w, model_selection::Role};

pub(crate) fn identifier(value: &str) -> Result<&str> {
    ene_core::id::validate_id(value).map_err(|_| invalid("invalid identifier"))?;
    Ok(value)
}

pub(crate) fn rule_id(rule: &w::Rule) -> Result<String> {
    store::fingerprint(&(
        &rule.receiver,
        &rule.operation,
        &rule.pattern,
        &rule.arguments_json,
    ))
}

pub(crate) async fn policy_rules(
    db: &mut sqlx::SqliteConnection,
) -> Result<(w::Policy, Vec<w::Rule>)> {
    Ok((store::policy(db).await?, store::list(db).await?))
}

impl Actor {
    pub(crate) async fn settings(&self) -> Result<w::Settings> {
        let mut db = self.db.acquire().await?;
        let connections: Vec<w::Connection> = store::list(&mut db).await?;
        let mut last_checks: Vec<w::ConnectionCheck> = store::list(&mut db).await?;
        last_checks.retain(|check| {
            connections.iter().any(|connection| {
                connection.id == check.connection_id
                    && connection.revision == check.connection_revision
            })
        });
        let (policy, rules) = policy_rules(&mut db).await?;
        let assignments = store::assignments(&mut db).await?;
        let plugins = self.host.plugins.installed().await?;
        Ok(w::Settings {
            connections,
            last_checks,
            policy: Some(policy).into(),
            assignments: Some(assignments).into(),
            rules,
            plugins: plugins
                .iter()
                .map(crate::plugins::Installed::wire)
                .collect(),
            presets: crate::model::presets::list(plugins.iter().filter(|plugin| plugin.enabled())),
            ..Default::default()
        })
    }

    /// Saves the models the host assigns to every role a companion leaves to it.
    pub(crate) async fn put_assignments(
        &mut self,
        mut value: w::Assignments,
    ) -> Result<w::Assignments> {
        let mut db = self.db.acquire().await?;
        let saved = store::assignments(&mut db).await?;
        check_assigned(&self.host.models, &mut db, &saved.models, &value.models).await?;
        drop(db);
        store::save_setting(&self.db, &mut value).await?;
        let level = value.resource_level.as_known().unwrap_or_default();
        self.host.local.limit(level).await;
        self.announce_settings().await?;
        Ok(value)
    }

    /// Downloads a model the host runs itself, and has it serve once it is ready.
    /// How a download failed stays in the model's install state.
    pub(crate) fn install(&mut self, request: w::InstallRequest) -> Result<()> {
        let model = request.model.into_option().unwrap_or_default();
        let role = model.role.as_known().unwrap_or_default();
        let host = self.host.clone();
        let installing = host.local.setup(role, &model.model, &host.shutdown)?;
        self.jobs.spawn(async move {
            if !installing.await {
                return;
            }
            let companion = request.companion_id;
            let assigned = host.call(async move |actor| actor.assign(&companion, model).await);
            if let Err(error) = assigned.await {
                tracing::warn!(%error, "an installed model could not be assigned");
            }
        });
        Ok(())
    }

    /// Has `model` serve its role for a companion, or without one for every
    /// companion that says nothing of its own, in the record as it is now.
    pub(crate) async fn assign(&mut self, companion: &str, model: w::ModelSelection) -> Result<()> {
        if companion.is_empty() {
            let mut assignments = store::assignments(&mut *self.db.acquire().await?).await?;
            serve(&mut assignments.models, model);
            self.put_assignments(assignments).await?;
        } else {
            let mut companion = self.companion(companion).await?;
            serve(&mut companion.models, model);
            self.put_companion(companion).await?;
        }
        Ok(())
    }

    pub(crate) async fn put_policy(&mut self, mut value: w::Policy) -> Result<w::Policy> {
        if value.text.len() > 12_000 {
            return Err(invalid("policy exceeds size limit"));
        }
        store::save_setting(&self.db, &mut value).await?;
        self.announce_settings().await?;
        Ok(value)
    }

    pub(crate) async fn put_rule(&mut self, mut value: w::Rule) -> Result<w::Rule> {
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
            return Err(reject(Reason::InvalidRule));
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
        store::save_setting(&self.db, &mut value).await?;
        self.announce_settings().await?;
        Ok(value)
    }

    /// Deletes a rule: its record.
    pub(crate) async fn delete_rule(&mut self, request: w::Id) -> Result<w::Empty> {
        let mut db = self.db.acquire().await?;
        store::delete::<w::Rule>(&mut db, &request.id).await?;
        drop(db);
        self.announce_settings().await?;
        Ok(w::Empty::default())
    }
}

/// Has `model` serve its role, in place of whatever did.
fn serve(models: &mut Vec<w::ModelSelection>, model: w::ModelSelection) {
    models.retain(|kept| kept.role != model.role);
    models.push(model);
}

/// Refuses assignments a save may not state, given the ones saved now: no empty
/// model, no role twice, and, for one that is not saved exactly as it stands, a
/// connection that exists and takes it.
///
/// What the host learns about a model later never keeps the rest of a record
/// from being saved.
pub(crate) async fn check_assigned(
    models: &Models,
    db: &mut sqlx::SqliteConnection,
    saved: &[w::ModelSelection],
    stated: &[w::ModelSelection],
) -> Result<()> {
    let mut roles = std::collections::HashSet::new();
    for model in stated {
        if model.model.is_empty()
            || !roles.insert(model.role)
            || model
                .role
                .as_known()
                .is_none_or(|role| role == Role::Unspecified)
        {
            return Err(reject(Reason::ModelRequired));
        }
        if saved.contains(model) {
            continue;
        }
        let connection = store::get::<w::Connection>(db, &model.connection_id)
            .await?
            .ok_or_else(|| reject(Reason::ProviderNotFound))?;
        models.check(&connection, model)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connection,
        testing::{TestActor, TestHost, agent, connection_to, provider, refusal, selection},
    };
    use anyhow::Context as _;

    /// What the host says the settings are, which is what they are.
    async fn announced(host: &mut TestHost) -> Result<w::Settings> {
        let told = std::iter::from_fn(|| host.events.try_recv().ok())
            .filter_map(|event| match event.payload? {
                w::event::Payload::Settings(settings) => Some(*settings),
                _ => None,
            })
            .last()
            .context("nobody was told")?;
        let kept = host.call(async |actor| actor.settings().await).await?;
        assert_eq!(told, kept);
        Ok(told)
    }

    /// Whoever watches the host sees a setting change, on whichever device it was
    /// changed.
    #[tokio::test]
    async fn every_change_of_the_settings_is_announced() -> Result<()> {
        let mut host = TestHost::new().await?;
        let policy = w::Policy {
            text: "Ask first.".into(),
            ..Default::default()
        };
        host.call(async |actor| actor.put_policy(policy).await)
            .await?;
        assert_eq!(announced(&mut host).await?.policy.text, "Ask first.");

        host.rule(w::RuleEffect::Deny, "work.shell").await?;
        let [rule] = &announced(&mut host).await?.rules[..] else {
            anyhow::bail!("one rule");
        };
        let rule = w::Id {
            id: rule.id.clone(),
            ..Default::default()
        };
        host.call(async |actor| actor.delete_rule(rule).await)
            .await?;
        assert_eq!(announced(&mut host).await?.rules, []);

        let change = w::ConnectionChange {
            connection: connection_to("cloud", provider("openai", "https://provider.invalid"))
                .into(),
            ..Default::default()
        };
        connection::save(host.host.clone(), change).await?;
        let has = |settings: &w::Settings| settings.connections.iter().any(|c| c.id == "cloud");
        assert!(has(&announced(&mut host).await?));

        let assignments = w::Assignments {
            models: vec![selection(Role::Dialogue, "cloud", "big")],
            ..Default::default()
        };
        host.call(async |actor| actor.put_assignments(assignments).await)
            .await?;
        assert_eq!(announced(&mut host).await?.assignments.models.len(), 1);

        connection::delete(host.host.clone(), "cloud".into()).await?;
        assert!(!has(&announced(&mut host).await?));

        let change = w::PluginChange {
            id: "web-search".into(),
            enabled: Some(true),
            ..Default::default()
        };
        crate::plugins::put_plugin(&host, change).await?;
        let plugins = announced(&mut host).await?.plugins;
        assert!(plugins.iter().any(|plugin| plugin.enabled));
        Ok(())
    }

    /// A model that is ready takes over its own role alone, for whoever it was
    /// downloaded for.
    #[tokio::test]
    async fn an_assigned_model_replaces_the_one_that_had_its_role() -> Result<()> {
        let mut actor = TestActor::new().await?;
        let cloud = provider("openai", "https://provider.invalid");
        actor.put_connection(connection_to("cloud", cloud)).await?;
        let model = |role: Role, model: &str| selection(role, "cloud", model);
        for owner in ["", "ene"] {
            for (role, name) in [
                (Role::Dialogue, "small"),
                (Role::Work, "worker"),
                (Role::Dialogue, "big"),
            ] {
                actor.assign(owner, model(role, name)).await?;
            }
        }
        let expected = [model(Role::Work, "worker"), model(Role::Dialogue, "big")];
        assert_eq!(actor.companion("ene").await?.models, expected);
        let settings = actor.settings().await?;
        assert_eq!(settings.assignments.models, expected);
        Ok(())
    }

    /// An agent does the work of a companion by itself, and answers for no other
    /// role.
    #[tokio::test]
    async fn an_agent_serves_the_work_role_alone() -> Result<()> {
        let mut actor = TestActor::new().await?;
        let harness = agent("harness", "opencode", &["acp"]);
        actor
            .save_connection(harness, connection::Key::Keep)
            .await?;
        let assigned = async |actor: &mut TestActor, role: Role| {
            let mut companion = actor.companion("ene").await?;
            companion.models = vec![selection(role, "harness", "agent")];
            actor.put_companion(companion).await
        };
        assert!(assigned(&mut actor, Role::Dialogue).await.is_err());
        let companion = assigned(&mut actor, Role::Work).await?;
        let work = actor.assigned(Some(&companion), Role::Work).await?;
        assert_eq!(work.agent().map(|a| a.program.as_str()), Some("opencode"));
        Ok(())
    }

    /// A companion says how it talks, works and sounds; a role of the host's
    /// machinery is not its own to name.
    #[tokio::test]
    async fn a_companion_that_names_a_role_of_the_hosts_machinery_is_refused() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let cloud = provider("openai-compatible", "https://provider.invalid/v1");
        actor.put_connection(connection_to("cloud", cloud)).await?;
        let mut companion = actor.companion("ene").await?;
        for role in [Role::Policy, Role::Embedding, Role::Transcription] {
            companion.models = vec![selection(role, "cloud", "fixture")];
            assert_eq!(
                refusal(actor.put_companion(companion.clone()).await),
                reject(Reason::InvalidCompanion).to_string(),
                "{role:?}"
            );
        }
        for role in [Role::Dialogue, Role::Work, Role::Synthesis] {
            companion.models = vec![selection(role, "cloud", "fixture")];
            companion = actor.put_companion(companion).await?;
        }
        Ok(())
    }

    /// The policy is one record a person edits: a save based on another
    /// revision than the stored one is refused, so two editors never silently
    /// undo each other.
    #[tokio::test]
    async fn a_policy_older_than_the_stored_one_is_refused() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let policy = |text: &str, revision| w::Policy {
            text: text.into(),
            revision,
            ..Default::default()
        };
        let first = actor.put_policy(policy("first", 0)).await?;
        let stale = actor.put_policy(policy("written from a copy", 0)).await;
        assert_eq!(refusal(stale), reject(Reason::ChangedElsewhere).to_string());
        let second = policy("second", first.revision);
        assert!(actor.put_policy(second).await?.revision > first.revision);
        assert_eq!(actor.settings().await?.policy.text, "second");
        Ok(())
    }
}
