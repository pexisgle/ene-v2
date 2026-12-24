//! Which model serves one role, read on the actor and opened off it.

use super::{Model, Models};
use crate::error::{Reason, Rejected, reject};
use anyhow::Result;
use ene_rpc::{self as w, model_selection::Role};
use sqlx::SqliteConnection;

/// The model that serves one role, as the companion and the host described it.
///
/// It is a value a job can carry: opening it is what reaches the connection, so
/// a job that never opens it costs no request.
#[derive(Clone)]
pub(crate) struct Assignment {
    pub(crate) models: Models,
    /// The companion whose conversation the model's prompt cache is routed to;
    /// `None` for what is asked for on nobody's behalf.
    pub(crate) companion: Option<String>,
    pub(crate) selection: w::ModelSelection,
    pub(crate) connection: w::Connection,
}

impl Models {
    /// Reads who serves `role` for `companion`, or for the host alone when it is
    /// nobody's, and refuses a connection a person turned off.
    pub(crate) async fn assigned(
        &self,
        db: &mut SqliteConnection,
        companion: Option<&w::Companion>,
        role: Role,
    ) -> Result<Assignment> {
        let host = crate::store::assignments(db).await?;
        let own = companion.map_or(&[][..], |companion| &companion.models[..]);
        let mut selection = role
            .serving(own, &host.models)
            .cloned()
            .ok_or(Rejected(Reason::ModelUnassigned))?;
        selection.role = role.into();
        let connection: w::Connection = crate::store::get(db, &selection.connection_id)
            .await?
            .ok_or(Rejected(Reason::ProviderNotFound))?;
        if !connection.enabled {
            return Err(reject(Reason::ProviderDisabled));
        }
        Ok(Assignment {
            models: self.clone(),
            companion: companion.map(|companion| companion.id.clone()),
            selection,
            connection,
        })
    }
}

impl Assignment {
    /// Reaches the model this role is served by, routing its prompt cache to the
    /// companion's own conversation when it serves one.
    pub(crate) async fn open(&self) -> Result<Model> {
        let mut model = self
            .models
            .model(self.selection.clone(), self.connection.clone())
            .await?;
        if let Some(companion) = &self.companion {
            model.cache_key = format!("{companion}:{}", model.cache_key);
        }
        Ok(model)
    }

    /// The program that does this role's work instead of a model, when the
    /// connection runs one.
    pub(crate) fn agent(&self) -> Option<&w::Command> {
        self.connection.agent()
    }

    /// How many tokens of history one request may carry, from what the host already
    /// knows. The server is not asked here: this runs on the actor, where no request
    /// may wait.
    pub(crate) fn window(&self) -> usize {
        let settings = self.models.settings(&self.connection, &self.selection);
        let typed = settings.ok().and_then(|settings| settings.window);
        self.models
            .window(&self.connection, &self.selection.model, typed)
            .tokens as usize
    }
}
