use crate::approval::ApprovalCommands as _;
use crate::plugins::PluginCommands as _;

use super::*;

#[allow(refining_impl_trait)]
impl w::SettingsService for Api {
    unary!(reset_history, w::Empty, w::Empty, |actor, _req| {
        crate::server::history::request(&actor.state)?;
        actor.host.shutdown.cancel();
        Ok(w::Empty::default())
    });

    unary!(get, w::Empty, w::Settings, |actor, _req| actor
        .settings()
        .await);
    unary!(
        put_connection,
        w::ConnectionChange,
        w::Connection,
        |actor, req| actor.put_connection(req).await
    );
    unary!(
        delete_connection,
        w::DeleteRequest,
        w::Empty,
        |actor, req| actor.delete_record("connection", req).await
    );
    unary!(
        set_credential,
        w::CredentialChange,
        w::Empty,
        |actor, req| actor.set_credential(req).await
    );
    unary!(put_policy, w::PolicyChange, w::Policy, |actor, req| actor
        .put_policy(req)
        .await);
    unary!(put_rule, w::RuleChange, w::Rule, |actor, req| actor
        .put_rule(req)
        .await);
    unary!(delete_rule, w::DeleteRequest, w::Empty, |actor, req| actor
        .delete_record("rule", req)
        .await);
    unary!(answer, w::ApprovalAnswer, w::Empty, |actor, req| actor
        .answer(req)
        .await);
    unary!(put_plugin, w::PluginChange, w::Plugin, |actor, req| actor
        .put_plugin(req)
        .await);
    unary!(delete_plugin, w::DeleteRequest, w::Empty, |actor, req| {
        actor.delete_record("plugin", req).await
    });
    unary!(audit_history, w::AuditQuery, w::Audit, |actor, req| {
        Ok(w::Audit {
            items: store::audit_history(&actor.db, req.before, req.limit).await?,
            ..Default::default()
        })
    });

    unary!(list_providers, w::Empty, w::ProviderList, |_actor, _req| {
        Ok(provider_catalog())
    });

    async fn models(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::ModelList> {
        let id = request.to_owned_message().id;
        let (models, connection) = self
            .0
            .call(move |actor| {
                Box::pin(async move { Ok((actor.models.clone(), actor.connection(&id).await?)) })
            })
            .await
            .map_err(rpc)?;
        let model = models
            .model(w::ModelSelection::default(), connection)
            .await
            .map_err(rpc)?;
        let ids = model.models().await.map_err(rpc)?;
        let metadata = ids
            .iter()
            .map(|id| models.catalog.metadata(&model.connection, id))
            .collect();
        Response::ok(w::ModelList {
            ids,
            metadata,
            ..Default::default()
        })
    }

    async fn mcp_tools(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::ModelList> {
        let id = request.to_owned_message().id;
        let (models, connection) = self
            .0
            .call(move |actor| {
                Box::pin(async move { Ok((actor.models.clone(), actor.connection(&id).await?)) })
            })
            .await
            .map_err(rpc)?;
        let cancel = self.0.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let mcp = Mcp::open(connection, &models, &cancel).await.map_err(rpc)?;
        let tools = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mcp.service.list_all_tools(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| ConnectError::unavailable("configured MCP unavailable"))?;
        let mut ids: Vec<_> = tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        ids.sort();
        ids.dedup();
        Response::ok(w::ModelList {
            ids,
            ..Default::default()
        })
    }

    async fn probe(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ProbeRequest>,
    ) -> ServiceResult<w::ProbeResult> {
        let request = request.to_owned_message();
        let id = request.connection_id.clone();
        let (models, connection) = self
            .0
            .call(move |actor| {
                Box::pin(async move { Ok((actor.models.clone(), actor.connection(&id).await?)) })
            })
            .await
            .map_err(rpc)?;
        let connection_id = connection.id.clone();
        let connection_revision = connection.revision;
        let cancel = self.0.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let result = check(&models, connection, request, &cancel).await;
        use w::probe_result::Status;
        let (status, message, dimensions) = match result {
            Ok(dimensions) => (Status::Ok, String::new(), dimensions),
            Err(error) => {
                let status = match error.code {
                    connectrpc::ErrorCode::Unauthenticated => Status::Authentication,
                    connectrpc::ErrorCode::PermissionDenied => Status::Access,
                    connectrpc::ErrorCode::ResourceExhausted => Status::Limit,
                    connectrpc::ErrorCode::InvalidArgument
                    | connectrpc::ErrorCode::FailedPrecondition => Status::Configuration,
                    _ => Status::Unreachable,
                };
                (
                    status,
                    error
                        .message
                        .unwrap_or_else(|| "provider unavailable".into()),
                    0,
                )
            }
        };
        let answer = w::ProbeResult {
            connection_id,
            connection_revision,
            checked_at: crate::actor::now(),
            status: status.into(),
            message,
            embedding_dimensions: dimensions,
            ..Default::default()
        };
        let persisted = answer.clone();
        self.0.call(move |actor| Box::pin(async move {
            let mut db = actor.db.acquire().await?;
            let current: Option<w::Connection> = store::get(&mut db, "connection", &persisted.connection_id).await?;
            if current.is_some_and(|entry| entry.revision == persisted.connection_revision) {
                sqlx::query("INSERT INTO records(kind,id,revision,body) VALUES('probe',?,1,?) ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body")
                    .bind(&persisted.connection_id).bind(sqlx::types::Json(&persisted)).execute(&mut *db).await?;
            }
            Ok(())
        })).await.map_err(rpc)?;
        Response::ok(answer)
    }
}

async fn check(
    models: &crate::model::Models,
    connection: w::Connection,
    request: w::ProbeRequest,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<u32, ConnectError> {
    if matches!(
        connection.kind.as_known(),
        Some(w::ProviderKind::McpHttp | w::ProviderKind::McpStdio)
    ) {
        let mcp = Mcp::open(connection, models, cancel).await.map_err(rpc)?;
        mcp.service
            .list_all_tools()
            .await
            .map_err(|_| ConnectError::unavailable("configured MCP unavailable"))?;
    } else if connection.kind == w::ProviderKind::Search {
        crate::web_search::probe(models, &connection, cancel)
            .await
            .map_err(rpc)?;
    } else if let Some(selection) = request.model.into_option() {
        if selection.connection_id != connection.id {
            return Err(ConnectError::invalid_argument(
                "model does not belong to this connection",
            ));
        }
        let model = models.model(selection, connection).await.map_err(rpc)?;
        use w::model_selection::Role;
        match model.selection.role.as_known() {
            Some(Role::Synthesis) => {
                crate::voice::synthesize(
                    &model,
                    "こんにちは",
                    request.voice,
                    &crate::voice::Tuning::default(),
                    cancel,
                )
                .await
                .map_err(rpc)?;
            }
            Some(Role::Transcription) => {
                crate::voice::transcribe(models, &model, 24_000, vec![0; 24_000], cancel)
                    .await
                    .map_err(rpc)?;
            }
            Some(Role::Embedding) => {
                let expected = if model.selection.dimensions != 0 {
                    model.selection.dimensions
                } else {
                    model.metadata.embedding_dimensions
                };
                let vectors = model
                    .embed(vec!["connection probe".into()], cancel)
                    .await
                    .map_err(rpc)?;
                let [vector] = vectors.as_slice() else {
                    return Err(ConnectError::failed_precondition(
                        "embedding engine returned an unexpected number of vectors",
                    ));
                };
                let actual = u32::try_from(vector.len()).unwrap_or_default();
                if actual == 0 || (expected != 0 && expected != actual) {
                    return Err(ConnectError::failed_precondition(
                        "embedding dimensions do not match the model configuration",
                    ));
                }
                return Ok(actual);
            }
            _ => {
                model.text("Reply briefly.", "OK").await.map_err(rpc)?;
            }
        }
    } else {
        if connection.adapter == "openrouter" {
            models
                .verify_openrouter_key(&connection)
                .await
                .map_err(rpc)?;
        }
        let model = models
            .model(w::ModelSelection::default(), connection)
            .await
            .map_err(rpc)?;
        model.models().await.map_err(rpc)?;
    }
    Ok(0)
}

fn provider_catalog() -> w::ProviderList {
    use ene_rpc::provider_choices::{CHAT, EMBEDDING, SEARCH, STT, TTS};
    use w::model_selection::Role;
    let groups: &[(&[ene_rpc::provider_choices::Preset], &[Role])] = &[
        (
            CHAT,
            &[
                Role::Dialogue,
                Role::Work,
                Role::Reflection,
                Role::Perception,
                Role::Policy,
            ],
        ),
        (TTS, &[Role::Synthesis]),
        (STT, &[Role::Transcription]),
        (EMBEDDING, &[Role::Embedding]),
        (SEARCH, &[]),
    ];
    let presets = groups
        .iter()
        .flat_map(|(presets, roles)| {
            presets.iter().map(|preset| w::ProviderPreset {
                kind: preset.kind.into(),
                adapter: preset.adapter.into(),
                label: preset.label.into(),
                endpoint: preset.endpoint.into(),
                signup_url: preset.signup_url.into(),
                options_json: preset.options.into(),
                roles: roles.iter().copied().map(Into::into).collect(),
                ..Default::default()
            })
        })
        .collect();
    w::ProviderList {
        presets,
        ..Default::default()
    }
}
