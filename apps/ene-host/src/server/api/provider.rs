//! What the providers of models offer: their models and voices, and what the host
//! installs.

use super::*;

/// Only the host's own runtime installs models.
fn local(connection: &str) -> Result<(), ConnectError> {
    if connection == crate::local::CONNECTION_ID {
        Ok(())
    } else {
        Err(ConnectError::failed_precondition(
            "this provider installs nothing",
        ))
    }
}

impl w::ProviderService for Api {
    async fn list_models(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelListRequest>,
    ) -> ServiceResult<w::ModelList> {
        let query = request.to_owned_message();
        let connection = self.connection(query.connection_id).await?;
        let connection_revision = connection.revision;
        let role = query.role.as_known().unwrap_or_default();
        let list = guarded(&self.0, self.0.models.list(role, connection)).await?;
        Response::ok(w::ModelList {
            models: list,
            connection_revision,
            ..Default::default()
        })
    }

    async fn describe_model(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelSelection>,
    ) -> ServiceResult<w::ModelSettings> {
        let selection = request.to_owned_message();
        let connection = self.connection(selection.connection_id.clone()).await?;
        let described = self.0.models.describe(connection, &selection);
        Response::ok(guarded(&self.0, described).await?)
    }

    async fn list_voices(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelSelection>,
    ) -> ServiceResult<w::VoiceCatalog> {
        let selection = request.to_owned_message();
        let connection = self.connection(selection.connection_id.clone()).await?;
        let voices = guarded(&self.0, self.0.models.voices(selection, connection)).await?;
        Response::ok(w::VoiceCatalog {
            voices,
            ..Default::default()
        })
    }

    async fn install(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::InstallRequest>,
    ) -> ServiceResult<w::Empty> {
        let request = request.to_owned_message();
        local(&request.model.connection_id)?;
        self.0
            .call(async move |actor| actor.install(request))
            .await
            .map_err(rpc)?;
        Response::ok(w::Empty::default())
    }

    async fn cancel_install(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelRef>,
    ) -> ServiceResult<w::Empty> {
        local(&request.to_owned_message().connection_id)?;
        self.0.local.cancel();
        Response::ok(w::Empty::default())
    }

    async fn uninstall(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelRef>,
    ) -> ServiceResult<w::Empty> {
        let target = request.to_owned_message();
        local(&target.connection_id)?;
        guarded(&self.0, self.0.local.remove_model(&target.model_id)).await?;
        Response::ok(w::Empty::default())
    }
}
