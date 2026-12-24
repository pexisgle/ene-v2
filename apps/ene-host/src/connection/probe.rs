//! Asking a connection whether it answers.

use crate::{
    actor::{Actor, Host},
    error::{Reason, conflict, reject, rejection, required},
    mcp::Server,
    model::Model,
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{self as w, Connection, model_selection::Role, probe_request::Target};
use futures_util::StreamExt as _;

/// Asks a connection, or one model of it, for an answer, and keeps how it went as
/// the connection's last check.
pub(crate) async fn probe(host: &Host, request: w::ProbeRequest) -> Result<w::ProbeAnswer> {
    let target = required(request.target, "a connection or a model to ask is required")?;
    let id = match &target {
        Target::ConnectionId(id) => id.clone(),
        Target::Model(selection) => selection.connection_id.clone(),
    };
    let connection = host
        .call(async move |actor| actor.connection(&id).await)
        .await?;
    let mut check = w::ConnectionCheck {
        connection_id: connection.id.clone(),
        connection_revision: connection.revision,
        ..Default::default()
    };
    let answered = Box::pin(ask(host, connection, target)).await;
    if let Err(error) = &answered {
        let reason = rejection(error).map_or(Reason::Unspecified, |refused| refused.0);
        check.failure = Some(reason.into());
    }
    host.call(async move |actor| keep(actor, check).await)
        .await?;
    Ok(w::ProbeAnswer {
        tools: answered?,
        ..Default::default()
    })
}

/// Keeps how a check went, unless the connection changed while it ran.
async fn keep(actor: &mut Actor, check: w::ConnectionCheck) -> Result<()> {
    let mut db = actor.db.acquire().await?;
    let current = store::get::<Connection>(&mut db, &check.connection_id).await?;
    ensure!(
        current.is_some_and(|current| current.revision == check.connection_revision),
        conflict("connection changed during the check")
    );
    store::put(&mut db, &check.connection_id, &check).await?;
    drop(db);
    actor.announce_settings().await
}

/// The names of an MCP server's tools, and nothing from a model.
async fn ask(host: &Host, connection: Connection, target: Target) -> Result<Vec<String>> {
    match target {
        Target::Model(selection) => {
            speak(host.models.model(*selection, connection).await?).await?;
        }
        Target::ConnectionId(_) => {
            if let Some(server) = Server::of_connection(connection.clone())? {
                // Why a server did not come up is its own affair, and what it
                // said may be private: it gave no answer.
                return tools(host, &server)
                    .await
                    .map_err(|error| match rejection(&error) {
                        Some(_) => error,
                        None => reject(Reason::ProviderUnavailable),
                    });
            }
            host.models.list(Role::Unspecified, connection).await?;
        }
    }
    Ok(Vec::new())
}

async fn tools(host: &Host, server: &Server) -> Result<Vec<String>> {
    let session = server.open(&host.credentials).await?;
    let listed = crate::mcp::list_tools(&session).await?;
    Ok(listed
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect())
}

/// Has a model do a little of what its role asks of it.
async fn speak(model: Model) -> Result<()> {
    match model.selection.role.as_known() {
        Some(Role::Synthesis) => {
            // The engine itself answers, so a phrase the host remembered cannot
            // keep a probe succeeding after the engine is gone.
            let voice = crate::voice::Voice::default();
            let mut said = model.samples("こんにちは", &voice);
            while let Some(samples) = said.next().await {
                samples?;
            }
        }
        Some(Role::Transcription) => {
            crate::voice::transcribe(&model, 24_000, vec![0; 24_000]).await?;
        }
        // One embed call says whether the engine answers: a width a person
        // pinned is already held to the answer there.
        Some(Role::Embedding) => drop(model.embed(vec!["connection probe".into()]).await?),
        _ => drop(model.text("Reply briefly.", "OK").await?),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestHost, connection_to, provider, selection, serve};
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    /// The audio query every engine that still runs answers.
    async fn audio_query() -> Json<Value> {
        Json(json!({
            "speedScale": 1.0,
            "pitchScale": 0.0,
            "intonationScale": 1.0,
            "prePhonemeLength": 0.1,
            "postPhonemeLength": 0.1,
            "outputStereo": false,
        }))
    }

    /// The engine answers each probe itself, so a phrase the host already said
    /// cannot keep a probe succeeding once the engine has stopped. A probe that
    /// got no answer is refused for the reason the settings keep.
    #[tokio::test]
    async fn a_probe_asks_every_time_and_keeps_why_it_failed() -> Result<()> {
        let host = TestHost::new().await?;
        let gone = Arc::new(AtomicBool::default());
        let stopped = Arc::clone(&gone);
        let speak = async move || match stopped.load(Ordering::SeqCst) {
            false => crate::voice::wav::encode_wav(24_000, &[0u8; 64]).into_response(),
            true => StatusCode::UNAUTHORIZED.into_response(),
        };
        let router = Router::new()
            .route("/audio_query", post(audio_query))
            .route("/streaming_synthesis", post(speak));
        let (_serving, endpoint) = serve(router).await?;
        let change = w::ConnectionChange {
            connection: connection_to("engine", provider("voicevox", &endpoint)).into(),
            ..Default::default()
        };
        crate::connection::save(host.host.clone(), change).await?;
        let request = w::ProbeRequest {
            target: Some(selection(Role::Synthesis, "engine", "3").into()),
            ..Default::default()
        };
        let checks = async || -> Result<Vec<_>> {
            let settings = host.call(async |actor| actor.settings().await).await?;
            let checks = settings.last_checks.into_iter();
            Ok(checks.map(|check| check.failure).collect())
        };
        probe(&host, request.clone()).await?;
        assert_eq!(checks().await?, [None]);
        gone.store(true, Ordering::SeqCst);
        let error = probe(&host, request).await.expect_err("the engine refuses");
        let reason = Reason::ProviderRejectedCredentials;
        assert_eq!(rejection(&error).map(|refused| refused.0), Some(reason));
        assert_eq!(checks().await?, [Some(reason.into())]);
        Ok(())
    }
}
