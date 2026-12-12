use super::*;

/// Only the host's own runtime installs models.
fn local(target: &w::ModelRef) -> Result<(), ConnectError> {
    if target.connection_id == crate::local::CONNECTION_ID {
        Ok(())
    } else {
        Err(ConnectError::failed_precondition(
            "this provider installs nothing",
        ))
    }
}

impl w::ProviderService for Api {
    unary!(list, w::Empty, w::ProviderList, |actor, _req| {
        let plugins = crate::plugins::enabled(&actor.db, &actor.state).await?;
        Ok(crate::model::presets::list(&plugins))
    });

    async fn list_models(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelListRequest>,
    ) -> ServiceResult<w::ModelList> {
        let query = request.to_owned_message();
        let (models, connection) = self.connection(query.id).await?;
        let connection_revision = connection.revision;
        let role = query.role.as_known();
        let list = guarded(&self.0, models.list(role, connection)).await?;
        Response::ok(w::ModelList {
            models: list,
            connection_revision,
            ..Default::default()
        })
    }

    async fn get_model(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelListRequest>,
    ) -> ServiceResult<w::ModelInfo> {
        let query = request.to_owned_message();
        let (models, connection) = self.connection(query.id).await?;
        let selection = w::ModelSelection {
            role: query.role,
            connection_id: connection.id.clone(),
            model: query.model.clone(),
            ..Default::default()
        };
        let voices = guarded(&self.0, async move {
            models.model(selection, connection).await?.voices().await
        })
        .await?;
        Response::ok(w::ModelInfo {
            id: query.model,
            voices: voices.into(),
            ..Default::default()
        })
    }

    async fn install(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::InstallRequest>,
    ) -> ServiceResult<w::Empty> {
        let request = request.to_owned_message();
        let target = request.target.as_option().cloned().unwrap_or_default();
        local(&target)?;
        self.0
            .call(move |actor| {
                Box::pin(async move {
                    let local = actor.models.local.clone();
                    if target.model_id.is_empty() {
                        actor.jobs.spawn(local.update(&actor.host.shutdown)?);
                        return Ok(());
                    }
                    if !request.assign_to.is_empty() {
                        actor.companion(&request.assign_to).await?;
                    }
                    let role = request
                        .role
                        .as_known()
                        .ok_or_else(|| crate::error::invalid("unknown model role"))?;
                    let run = local.setup(
                        role,
                        &target.model_id,
                        request.assign_to,
                        &actor.host.shutdown,
                    )?;
                    let host = actor.host.clone();
                    actor.jobs.spawn(async move {
                        // The download runs off the actor; only its result
                        // comes back to it, and only while still current.
                        let Ok(applied) = run.await else { return };
                        let generation = applied.generation;
                        let outcome = host
                            .call(move |actor| Box::pin(crate::local::apply(actor, applied)))
                            .await;
                        if let Err(error) = outcome {
                            local.finish(generation, Some(&error));
                        }
                    });
                    Ok(())
                })
            })
            .await
            .map_err(rpc)?;
        Response::ok(w::Empty::default())
    }

    async fn cancel_install(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelRef>,
    ) -> ServiceResult<w::Empty> {
        local(&request.to_owned_message())?;
        self.local().await?.cancel();
        Response::ok(w::Empty::default())
    }

    async fn uninstall(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ModelRef>,
    ) -> ServiceResult<w::Empty> {
        let target = request.to_owned_message();
        local(&target)?;
        let local = self.local().await?;
        guarded(&self.0, async move {
            local.remove_model(&target.model_id).await
        })
        .await?;
        Response::ok(w::Empty::default())
    }
}

impl Api {
    async fn local(&self) -> Result<crate::local::Local, ConnectError> {
        self.0
            .call(|actor| Box::pin(async { Ok(actor.models.local.clone()) }))
            .await
            .map_err(rpc)
    }
}
