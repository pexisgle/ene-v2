//! What a person saves in the settings.

use super::*;

impl w::SettingsService for Api {
    unary!(erase_history, w::Empty, w::Empty, |actor, _req| {
        crate::server::history::erase(actor).await?;
        Ok(w::Empty::default())
    });

    async fn put_connection(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ConnectionChange>,
    ) -> ServiceResult<w::Connection> {
        let job = crate::connection::save(self.0.clone(), request.to_owned_message());
        Response::ok(self.run_job(job).await.map_err(rpc)?)
    }
    async fn delete_connection(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::Empty> {
        let job = crate::connection::delete(self.0.clone(), request.to_owned_message().id);
        Response::ok(self.run_job(job).await.map_err(rpc)?)
    }
    unary!(put_policy, w::Policy, w::Policy, |actor, req| actor
        .put_policy(req)
        .await);
    unary!(
        put_assignments,
        w::Assignments,
        w::Assignments,
        |actor, req| actor.put_assignments(req).await
    );
    unary!(put_rule, w::Rule, w::Rule, |actor, req| actor
        .put_rule(req)
        .await);
    unary!(delete_rule, w::Id, w::Empty, |actor, req| actor
        .delete_rule(req)
        .await);
    async fn put_plugin(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::PluginChange>,
    ) -> ServiceResult<w::Plugin> {
        let (host, change) = (self.0.clone(), request.to_owned_message());
        let job = async move { crate::plugins::put_plugin(&host, change).await };
        Response::ok(self.run_job(job).await.map_err(rpc)?)
    }
    async fn install_plugin(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::PluginPackage>,
    ) -> ServiceResult<w::Plugin> {
        let (host, archive) = (self.0.clone(), request.to_owned_message().archive);
        let job = async move { crate::plugins::install(&host, archive).await };
        Response::ok(self.run_job(job).await.map_err(rpc)?)
    }
    async fn delete_plugin(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::Empty> {
        let (host, id) = (self.0.clone(), request.to_owned_message().id);
        let job = async move { crate::plugins::delete_plugin(&host, id).await };
        Response::ok(self.run_job(job).await.map_err(rpc)?)
    }

    async fn probe(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ProbeRequest>,
    ) -> ServiceResult<w::ProbeAnswer> {
        let probe = crate::connection::probe(&self.0, request.to_owned_message());
        Response::ok(guarded(&self.0, probe).await?)
    }
}
