use super::*;

impl Api {
    async fn local(&self) -> Result<crate::local::Local, ConnectError> {
        self.0
            .call(|actor| Box::pin(async { Ok(actor.models.local.clone()) }))
            .await
            .map_err(rpc)
    }
}

impl w::LocalRuntimeService for Api {
    async fn get(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<w::LocalRuntime> {
        let local = self.local().await?;
        Response::ok(guarded(&self.0, async move { Ok(local.status().await) }).await?)
    }

    async fn setup(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::LocalSetupRequest>,
    ) -> ServiceResult<w::LocalJob> {
        let request = request.to_owned_message();
        let job = self
            .0
            .call(move |actor| {
                Box::pin(async move {
                    if !request.companion_id.is_empty() {
                        actor.companion(&request.companion_id).await?;
                    }
                    let local = actor.models.local.clone();
                    let (job, run) = local.setup(request, &actor.host.shutdown)?;
                    let host = actor.host.clone();
                    actor.jobs.spawn(async move {
                        // The installs run off the actor; only their result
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
                    Ok(job)
                })
            })
            .await
            .map_err(rpc)?;
        Response::ok(job)
    }

    async fn check_updates(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<w::LocalRuntime> {
        let local = self.local().await?;
        let status = guarded(&self.0, async move {
            local.check_updates().await?;
            Ok(local.status().await)
        })
        .await?;
        Response::ok(status)
    }

    async fn update(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<w::LocalJob> {
        let job = self
            .0
            .call(|actor| {
                Box::pin(async move {
                    let (job, run) = actor.models.local.update(&actor.host.shutdown)?;
                    actor.jobs.spawn(run);
                    Ok(job)
                })
            })
            .await
            .map_err(rpc)?;
        Response::ok(job)
    }

    async fn remove_model(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::LocalRuntime> {
        let id = request.to_owned_message().id;
        let local = self.local().await?;
        let status = guarded(&self.0, async move {
            local.remove_model(&id).await?;
            Ok(local.status().await)
        })
        .await?;
        Response::ok(status)
    }

    async fn cancel(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<w::Empty> {
        self.local().await?.cancel();
        Response::ok(w::Empty::default())
    }

    async fn set_resource_level(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::LocalResourceLevel>,
    ) -> ServiceResult<w::LocalRuntime> {
        let level = request.to_owned_message().level;
        let local = self.local().await?;
        let status = guarded(&self.0, async move {
            local.set_level(&level).await?;
            Ok(local.status().await)
        })
        .await?;
        Response::ok(status)
    }
}
