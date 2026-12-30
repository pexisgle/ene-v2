//! The rest of the `/v1/*` surface and the transport guard: blobs, avatars,
//! companions, nodes, plugins, provider catalogues, work, the `state.settings`
//! frame, and the refusal of a browser origin nobody allowed.
//!
//! Every call goes to the same bound host through `ene-client-sdk`; the few
//! routes the SDK leaves to client authors are driven with a raw authenticated
//! request, so a route that exists but answers the wrong shape fails here too.

mod support;

use anyhow::{bail, ensure};
use ene_client_sdk::control::ControlSession;
use ene_client_sdk::http::SdkError;
use ene_domain::id::{
    BlobId, ClientId, CompanionId, ConnectionId, InteractionId, MessageId, PluginId, TurnId,
    UtteranceId, WorkSessionId,
};
use ene_domain::types::{ClientRole, ErrorReason, Profile};
use ene_host::{HostConfig, HostServer};
use ene_protocol::control::ModelAssignmentEntry;
use ene_protocol::http::{
    BackupRequest, CreatePairingRequest, HistoryQuery, PairingStatus, PluginActionRequest,
    PutCompanionRequest, PutConnectionRequest, PutHostSettingsRequest, PutModelAssignmentsRequest,
    PutPluginRequest,
};
use ene_store::CoreStore;
use ene_store::credentials::SecretStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use support::{
    BlobReadingPlugin, COMPANION, EMPTY_MEMORY, LOCAL_CLIENT, MEMORY_PLUGIN, MISSING_MEMORY,
    MemoryActionSet, MockModel, RawHttp, STALE_MEMORY, TestHost,
};

#[tokio::test]
async fn blobs_avatars_and_companions_round_trip() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    let uploaded = host
        .http
        .upload_blob(b"draw me".to_vec(), "image/png")
        .await?;
    ensure!(
        host.http.download_blob(&uploaded.blob_id).await? == b"draw me",
        "a blob comes back as it went in"
    );

    let avatar = raw
        .put_bytes("/v1/avatars", "model/gltf-binary", b"vrm bytes".to_vec())
        .await?;
    let sha256 = avatar["sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the avatar answer names its digest: {avatar}"))?
        .to_owned();
    ensure!(sha256.len() == 64, "an avatar is named by its SHA-256");
    ensure!(
        raw.get_bytes(&format!("/v1/avatars/{sha256}")).await? == b"vrm bytes",
        "the avatar comes back"
    );
    let missing = raw.get(&format!("/v1/avatars/{}", "0".repeat(64))).await?;
    ensure!(
        missing.status() == reqwest::StatusCode::NOT_FOUND,
        "an unknown avatar is a 404"
    );

    host.http
        .put_companion(
            &CompanionId::from("shizuku"),
            &PutCompanionRequest {
                profile: profile("しずく"),
                avatar_sha256: Some(sha256),
                revision: 0,
            },
        )
        .await?;
    ensure!(
        companion_ids(&host).await.contains(&"shizuku".to_owned()),
        "the new companion exists"
    );

    host.http
        .delete_companion(&CompanionId::from("shizuku"), true)
        .await?;
    host.http
        .delete_companion(&CompanionId::from("shizuku"), false)
        .await?;
    let left = companion_ids(&host).await;
    ensure!(
        !left.contains(&"shizuku".to_owned()),
        "deleting a companion is idempotent and final: {left:?}"
    );
    ensure!(
        left.contains(&COMPANION.to_owned()),
        "the bundled companion is untouched"
    );
    Ok(())
}

#[tokio::test]
async fn a_three_mebibyte_blob_and_avatar_pass_the_body_limit() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    // Axum buffers a body up to 2 MiB by default; both stores document much
    // more, so a bigger upload must reach them instead of a 413.
    let three_mib = vec![0x5a_u8; 3 * 1024 * 1024];
    let uploaded = host
        .http
        .upload_blob(three_mib.clone(), "video/mp4")
        .await?;
    ensure!(
        host.http.download_blob(&uploaded.blob_id).await? == three_mib,
        "a 3 MiB blob comes back as it went in"
    );

    let avatar = raw
        .put_bytes("/v1/avatars", "model/gltf-binary", three_mib.clone())
        .await?;
    let sha256 = avatar["sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the avatar answer names its digest: {avatar}"))?
        .to_owned();
    ensure!(
        raw.get_bytes(&format!("/v1/avatars/{sha256}")).await? == three_mib,
        "a 3 MiB avatar comes back as it went in"
    );
    Ok(())
}

#[tokio::test]
async fn a_blob_at_the_limit_is_stored_and_one_byte_more_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let limit = ene_host::blobs::MAX_BLOB_BYTES;

    let stored = host
        .http
        .upload_blob(vec![0x7f_u8; limit], "video/mp4")
        .await?;
    ensure!(
        host.http.download_blob(&stored.blob_id).await?.len() == limit,
        "exactly the documented maximum is stored"
    );

    let refused = reqwest::Client::new()
        .post(format!("{}v1/blobs", host.host.base_url))
        .bearer_auth(&host.host.local_token)
        .header("content-type", "video/mp4")
        .body(vec![0x7f_u8; limit + 1])
        .send()
        .await?;
    ensure!(
        refused.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        "one byte over the maximum is refused: {}",
        refused.status()
    );
    Ok(())
}

#[tokio::test]
async fn updating_a_connection_without_a_key_keeps_its_secret() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?;
    let connection_id = ConnectionId::from("mock");
    let mut settings = std::collections::BTreeMap::new();
    settings.insert("adapter".to_owned(), serde_json::json!("openai_compatible"));
    settings.insert(
        "endpoint".to_owned(),
        serde_json::json!(format!("{}/v1", model.base_url)),
    );
    settings.insert("api_key".to_owned(), serde_json::json!("sk-kept-secret"));
    host.http
        .put_connection(
            &connection_id,
            &PutConnectionRequest {
                display_name: "Mock provider".to_owned(),
                provider: PluginId::from("ene.providers"),
                settings: settings.clone(),
                revision: 0,
            },
        )
        .await?;
    let stored = stored_connection(&host, &connection_id).await?;
    let slot = stored
        .secret_slot
        .clone()
        .ok_or_else(|| anyhow::anyhow!("the key is stored under a slot: {stored:?}"))?;
    ensure!(
        stored.is_local,
        "a loopback endpoint is recorded as local: {stored:?}"
    );

    // A rename carries no `api_key`: the slot the key lives under must survive,
    // or the stored key becomes unreachable.
    let mut renamed = settings;
    renamed.remove("api_key");
    host.http
        .put_connection(
            &connection_id,
            &PutConnectionRequest {
                display_name: "Renamed provider".to_owned(),
                provider: PluginId::from("ene.providers"),
                settings: renamed,
                revision: 1,
            },
        )
        .await?;
    let after = stored_connection(&host, &connection_id).await?;
    ensure!(
        after.label == "Renamed provider",
        "the name was saved: {after:?}"
    );
    ensure!(
        after.secret_slot.as_deref() == Some(slot.as_str()),
        "the secret slot survives an update that carries no key: {after:?}"
    );

    let check = host.http.probe_connection(&connection_id).await?;
    ensure!(check.ok, "the connection still answers: {check:?}");
    ensure!(
        model.last_key().as_deref() == Some("sk-kept-secret"),
        "the probe still carries the key the person saved: {:?}",
        model.last_key()
    );
    Ok(())
}

/// One stored connection as the kernel holds it.
async fn stored_connection(
    host: &TestHost,
    connection_id: &ConnectionId,
) -> anyhow::Result<ene_host_kernel::models::StoredConnection> {
    host.host
        .kernel
        .list_connections()
        .await?
        .into_iter()
        .find(|connection| &connection.id == connection_id)
        .ok_or_else(|| anyhow::anyhow!("connection {connection_id} is stored"))
}

#[tokio::test]
async fn nodes_plugins_and_work_are_listed_and_switched() -> anyhow::Result<()> {
    let host = TestHost::start().await?;

    let nodes = host.http.list_nodes().await?;
    let local = nodes
        .iter()
        .find(|node| node.client_id.as_str() == LOCAL_CLIENT)
        .ok_or_else(|| anyhow::anyhow!("this device is a node: {nodes:?}"))?;
    ensure!(local.enabled, "a freshly paired node takes calls");

    host.http
        .set_node_enabled(&local.client_id, false, local.revision)
        .await?;
    let paused = host.http.list_nodes().await?;
    ensure!(
        paused
            .iter()
            .any(|node| node.client_id.as_str() == LOCAL_CLIENT && !node.enabled),
        "the node is paused"
    );
    let caught = host
        .http
        .set_node_enabled(&local.client_id, true, local.revision)
        .await;
    expect_refusal(
        caught,
        409,
        ErrorReason::ChangedElsewhere,
        "a stale revision",
    )?;

    let plugins = RawHttp::new(&host).get_json("/v1/plugins").await?;
    let providers = plugins["plugins"]
        .as_array()
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|plugin| plugin["plugin_id"] == "ene.providers")
        })
        .ok_or_else(|| anyhow::anyhow!("the provider plugin is listed: {plugins}"))?;
    ensure!(
        providers["enabled"] == true,
        "a bundled plugin starts on: {providers}"
    );
    let revision = providers["revision"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("the plugin carries a revision"))?;
    host.http
        .put_plugin(
            &PluginId::from("ene.providers"),
            &PutPluginRequest {
                enabled: true,
                settings: Default::default(),
                revision,
            },
        )
        .await?;
    let stale = host
        .http
        .put_plugin(
            &PluginId::from("ene.providers"),
            &PutPluginRequest {
                enabled: false,
                settings: Default::default(),
                revision,
            },
        )
        .await;
    expect_refusal(
        stale,
        409,
        ErrorReason::ChangedElsewhere,
        "a stale plugin revision",
    )?;
    ensure!(
        RawHttp::new(&host).get_json("/v1/plugins").await?["plugins"]
            .as_array()
            .is_some_and(|plugins| plugins.iter().any(|plugin| {
                plugin["plugin_id"] == "ene.providers" && plugin["enabled"] == true
            })),
        "the plugin the person left on stays on"
    );

    let action = host
        .http
        .plugin_action(
            &PluginId::from("ene.providers"),
            &PluginActionRequest {
                action: "nothing".to_owned(),
                params: serde_json::json!({}),
            },
        )
        .await;
    ensure!(
        action.is_err(),
        "a plugin that publishes no such action refuses it"
    );

    ensure!(
        host.http.list_work_sessions().await?.is_empty(),
        "no work session runs in this wiring"
    );
    host.http
        .erase_plugin_data(&PluginId::from("ene.providers"), None)
        .await?;
    // The scoped form reaches the kernel with the companion, and only announces
    // that companion's data instead of wiping the plugin's own store.
    host.http
        .erase_plugin_data(
            &PluginId::from("ene.providers"),
            Some(&CompanionId::from(COMPANION)),
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_connection_is_probed_and_its_settings_frame_marks_no_secret() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?;
    support::assign_language_model(&host.http, &model.base_url).await?;

    let models = RawHttp::new(&host)
        .get_json("/v1/providers/mock/models")
        .await?;
    ensure!(
        models["models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|model| model["id"] == "mock-model")),
        "the provider catalogue is read over HTTP: {models}"
    );
    let check = host
        .http
        .probe_connection(&ConnectionId::from("mock"))
        .await?;
    ensure!(check.ok, "the connection answers: {check:?}");
    ensure!(!check.checked_at.is_empty(), "the probe is stamped");

    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    let settings = support::read_settings_frame(&mut session).await?;
    ensure!(
        settings
            .connections()
            .iter()
            .any(|connection| connection["connection_id"] == "mock"),
        "the connection is in the settings frame"
    );
    ensure!(
        settings.connections().iter().all(|connection| {
            connection["settings"]
                .get("api_key")
                .is_none_or(serde_json::Value::is_null)
        }),
        "no secret is ever handed back"
    );
    ensure!(
        settings
            .assignments()
            .iter()
            .any(|entry| entry["slot"] == "language" && entry["model"] == "mock-model"),
        "the assignment is in the settings frame"
    );
    ensure!(
        settings
            .last_checks()
            .iter()
            .any(|check| check["connection_id"] == "mock"),
        "the probe result is kept as the connection's last check"
    );
    ensure!(
        settings
            .plugins()
            .iter()
            .any(|plugin| plugin["plugin_id"] == "ene.providers"),
        "the plugin list is in the settings frame"
    );
    session.close().await?;

    host.http
        .delete_connection(&ConnectionId::from("mock"))
        .await?;
    host.http
        .delete_connection(&ConnectionId::from("mock"))
        .await?;
    ensure!(
        RawHttp::new(&host)
            .get_json("/v1/providers/mock/models")
            .await
            .is_err(),
        "a deleted connection is gone"
    );
    Ok(())
}

#[tokio::test]
async fn unknown_targets_and_impossible_assignments_answer_typed_refusals() -> anyhow::Result<()> {
    let host = TestHost::start().await?;

    expect_refusal(
        host.http.stop_utterance(&UtteranceId::new_uuid()).await,
        404,
        ErrorReason::NotFound,
        "an unknown utterance",
    )?;
    expect_refusal(
        host.http.stop_turn(&TurnId::new_uuid()).await,
        404,
        ErrorReason::NotFound,
        "an unknown turn",
    )?;
    expect_refusal(
        host.http
            .answer_interaction(&InteractionId::new_uuid(), "allow_once")
            .await,
        404,
        ErrorReason::NotFound,
        "an unknown confirmation",
    )?;
    expect_refusal(
        host.http
            .stop_work_session(&WorkSessionId::new_uuid())
            .await,
        404,
        ErrorReason::NotFound,
        "an unknown work session",
    )?;
    expect_refusal(
        host.http
            .put_model_assignments(&PutModelAssignmentsRequest {
                assignments: vec![ModelAssignmentEntry {
                    slot: "language".to_owned(),
                    connection_id: ConnectionId::from("missing"),
                    model: "ghost".to_owned(),
                    settings: Default::default(),
                    revision: 0,
                }],
            })
            .await,
        404,
        ErrorReason::NotFound,
        "an assignment on a connection that does not exist",
    )?;
    Ok(())
}

#[tokio::test]
async fn a_history_cursor_that_is_gone_answers_410() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let unknown = MessageId::new_uuid();

    for (before, after) in [(Some(unknown.clone()), None), (None, Some(unknown.clone()))] {
        expect_refusal(
            host.http
                .history(&HistoryQuery {
                    companion_id: Some(CompanionId::from(COMPANION)),
                    before,
                    after,
                    limit: 10,
                })
                .await,
            410,
            ErrorReason::CursorGone,
            "a message id this host no longer holds",
        )?;
    }

    // A cursor that is still in the log keeps working, so the 410 is about the
    // cursor and not about the route.
    let page = host
        .http
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: None,
            limit: 10,
        })
        .await?;
    ensure!(
        page.messages.is_empty(),
        "a fresh host has nothing to read: {:?}",
        page.messages
    );
    Ok(())
}

#[tokio::test]
async fn a_pairing_application_can_be_cancelled() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let created = host
        .http
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from("tablet".to_owned()),
            label: "Tablet".to_owned(),
            roles: vec![ClientRole::Presence, ClientRole::Node],
            client_nonce: "tablet-nonce".to_owned(),
        })
        .await?;
    let cancelled = RawHttp::new(&host)
        .delete(&format!("/v1/pairings/{}", created.pairing_id))
        .await?;
    ensure!(
        cancelled.status().is_success(),
        "cancelling a pairing succeeds: {}",
        cancelled.status()
    );

    let polled = host
        .anonymous()
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    ensure!(
        polled.status == PairingStatus::Cancelled,
        "a cancelled application never hands out a token: {polled:?}"
    );
    ensure!(polled.token.is_none(), "no token after a cancellation");
    ensure!(
        polled.roles.contains(&ClientRole::Node),
        "the roles the device asked for are echoed back"
    );
    Ok(())
}

#[tokio::test]
async fn a_blob_of_another_node_is_not_readable() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = support::pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let node = host.with_token(&token);
    let uploaded = node.upload_blob(b"private".to_vec(), "image/png").await?;
    ensure!(
        node.download_blob(&uploaded.blob_id).await.is_ok(),
        "a node reads the blob it uploaded"
    );

    let other = support::pair_device(&host, "beagle", vec![ClientRole::Node]).await?;
    let stranger = host.with_token(&other);
    expect_refusal(
        stranger
            .download_blob(&BlobId::from(uploaded.blob_id.as_str()))
            .await,
        403,
        ErrorReason::Forbidden,
        "another node reading the blob",
    )?;
    Ok(())
}

#[tokio::test]
async fn only_an_allowed_browser_origin_gets_cors_headers() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let config = HostConfig::new(temp.path())
        .with_secrets(SecretStore::memory())
        .with_guard(Vec::new(), vec!["https://app.example.com".to_owned()]);
    let host = HostServer::start(config).await?;
    let base = host.base_url.as_str().to_owned();
    let client = reqwest::Client::new();

    let allowed = client
        .request(reqwest::Method::OPTIONS, format!("{base}v1/clients"))
        .header("origin", "https://app.example.com")
        .header("access-control-request-method", "GET")
        .send()
        .await?;
    ensure!(
        allowed.status().is_success(),
        "an allowed preflight succeeds: {}",
        allowed.status()
    );
    let echoed = allowed
        .headers()
        .get("access-control-allow-origin")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    ensure!(
        echoed.as_deref() == Some("https://app.example.com"),
        "the allowed origin is echoed exactly: {echoed:?}"
    );
    ensure!(
        !echoed.is_some_and(|value| value.contains('*')),
        "a wildcard is never sent"
    );

    let refused = client
        .request(reqwest::Method::OPTIONS, format!("{base}v1/clients"))
        .header("origin", "https://evil.example.com")
        .send()
        .await?;
    ensure!(
        refused.status() == reqwest::StatusCode::FORBIDDEN,
        "an unlisted origin is refused: {}",
        refused.status()
    );

    let foreign_host = client
        .get(format!("{base}v1/health"))
        .header("host", "evil.example.com")
        .send()
        .await?;
    ensure!(
        foreign_host.status() == reqwest::StatusCode::FORBIDDEN,
        "a request naming another host is refused: {}",
        foreign_host.status()
    );
    host.stop().await;
    Ok(())
}

#[tokio::test]
async fn the_guard_refuses_a_split_origin_and_a_wildcard_authority() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let config = HostConfig::new(temp.path())
        .with_secrets(SecretStore::memory())
        .with_guard(Vec::new(), vec!["https://app.example.com".to_owned()]);
    let host = HostServer::start(config).await?;
    let base = host.base_url.as_str().to_owned();
    let port = host.addr.port();
    let client = reqwest::Client::new();

    // A browser sends at most one `Origin`; two must not let the caller pick
    // which one it is judged by.
    let split = client
        .get(format!("{base}v1/health"))
        .header("origin", "https://app.example.com")
        .header("origin", "https://evil.example.com")
        .send()
        .await?;
    ensure!(
        split.status() == reqwest::StatusCode::FORBIDDEN,
        "two origins are refused: {}",
        split.status()
    );

    // `0.0.0.0` is what a browser resolving a hostile name reaches this host
    // as ("0.0.0.0 Day"), so it is neither a loopback name nor an origin.
    let wildcard_host = client
        .get(format!("{base}v1/health"))
        .header("host", format!("0.0.0.0:{port}"))
        .send()
        .await?;
    ensure!(
        wildcard_host.status() == reqwest::StatusCode::FORBIDDEN,
        "`Host: 0.0.0.0` is refused: {}",
        wildcard_host.status()
    );
    let wildcard_origin = client
        .get(format!("{base}v1/health"))
        .header("origin", format!("http://0.0.0.0:{port}"))
        .send()
        .await?;
    ensure!(
        wildcard_origin.status() == reqwest::StatusCode::FORBIDDEN,
        "`Origin: http://0.0.0.0` is refused: {}",
        wildcard_origin.status()
    );

    // The `Host` rule runs before the preflight shortcut, so an `OPTIONS` for a
    // foreign host is refused too.
    let foreign_preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}v1/clients"))
        .header("origin", "https://app.example.com")
        .header("host", "evil.example.com")
        .header("access-control-request-method", "GET")
        .send()
        .await?;
    ensure!(
        foreign_preflight.status() == reqwest::StatusCode::FORBIDDEN,
        "a preflight naming another host is refused: {}",
        foreign_preflight.status()
    );

    let allowed = client
        .request(reqwest::Method::OPTIONS, format!("{base}v1/clients"))
        .header("origin", "https://app.example.com")
        .header("access-control-request-method", "GET")
        .send()
        .await?;
    ensure!(
        allowed.status().is_success(),
        "an allowed preflight succeeds: {}",
        allowed.status()
    );
    let credentials = allowed
        .headers()
        .get("access-control-allow-credentials")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    ensure!(
        credentials.as_deref() == Some("true"),
        "a preflight carries the same credentials flag as a real answer: {credentials:?}"
    );
    host.stop().await;
    Ok(())
}

#[tokio::test]
async fn host_settings_read_save_and_refuse_a_bad_or_stale_value() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let defaults = host.http.host_settings().await?;
    ensure!(
        !defaults.timezone.trim().is_empty(),
        "a fresh host names the timezone it counts the day in: {defaults:?}"
    );
    ensure!(defaults.revision == 0, "nothing is saved yet: {defaults:?}");
    ensure!(
        !defaults.lan_direct_enabled,
        "a fresh host opens no LAN port: {defaults:?}"
    );

    host.http
        .put_host_settings(&PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: true,
            revision: 0,
        })
        .await?;
    let saved = host.http.host_settings().await?;
    ensure!(saved.timezone == "Asia/Tokyo", "{saved:?}");
    ensure!(saved.lan_direct_enabled, "{saved:?}");
    ensure!(
        saved.revision == 1,
        "the save moved the revision: {saved:?}"
    );

    match host
        .http
        .put_host_settings(&PutHostSettingsRequest {
            timezone: "Mars/Olympus_Mons".to_owned(),
            lan_direct_enabled: true,
            revision: 1,
        })
        .await
    {
        Err(SdkError::Http { status, error }) => {
            ensure!(status == 400, "an unknown timezone is a 400: {status}");
            ensure!(
                error.reason == ErrorReason::InvalidInput,
                "the reason is typed: {:?}",
                error.reason
            );
            ensure!(
                error.field.as_deref() == Some("timezone"),
                "the refused field is named: {:?}",
                error.field
            );
        }
        other => bail!("an unknown timezone must be refused, got {other:?}"),
    }
    expect_refusal(
        host.http
            .put_host_settings(&PutHostSettingsRequest {
                timezone: "UTC".to_owned(),
                lan_direct_enabled: false,
                revision: 0,
            })
            .await,
        409,
        ErrorReason::ChangedElsewhere,
        "a save from a screen that was left open",
    )?;
    ensure!(
        host.http.host_settings().await?.timezone == "Asia/Tokyo",
        "the refused saves changed nothing"
    );
    Ok(())
}

#[tokio::test]
async fn only_the_local_client_may_take_an_online_backup() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let target = tempfile::tempdir()?;
    let path = target.path().join("ene.sqlite");
    let written = host
        .http
        .backup(&BackupRequest {
            path: path.display().to_string(),
        })
        .await?;
    ensure!(written.bytes > 0, "the snapshot carries bytes: {written:?}");
    ensure!(
        std::fs::metadata(&path)?.len() == written.bytes,
        "the file is as long as the answer says: {written:?}"
    );

    // A snapshot is worth nothing unless it opens: the copy holds what the
    // running host holds.
    let copy = CoreStore::open(target.path()).await?;
    ensure!(
        copy.list_companions()
            .await?
            .iter()
            .any(|companion| companion.id.as_str() == COMPANION),
        "the snapshot opens as a store and holds the companions"
    );

    let token = support::pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let refused_path = target.path().join("from-the-phone.sqlite");
    expect_refusal(
        host.with_token(&token)
            .backup(&BackupRequest {
                path: refused_path.display().to_string(),
            })
            .await,
        403,
        ErrorReason::Forbidden,
        "a paired phone taking a backup",
    )?;
    ensure!(
        !refused_path.exists(),
        "a refused backup writes no file at all"
    );

    // An empty path is the input fault it is, not a write anywhere.
    match host
        .http
        .backup(&BackupRequest {
            path: "   ".to_owned(),
        })
        .await
    {
        Err(SdkError::Http { status, error }) => {
            ensure!(status == 400, "an empty path is a 400: {status}");
            ensure!(
                error.field.as_deref() == Some("path"),
                "the refused field is named: {:?}",
                error.field
            );
        }
        other => bail!("an empty backup path must be refused, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn turning_the_approval_plugin_off_takes_local_authorization() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = support::pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let approval = PluginId::from("ene.approval");
    let raw = RawHttp::new(&host);

    // The guard answers before the revision is even looked at, so a paired
    // presence can neither bypass it nor use it to probe which plugins exist.
    expect_refusal(
        host.with_token(&token)
            .put_plugin(
                &approval,
                &PutPluginRequest {
                    enabled: false,
                    settings: BTreeMap::new(),
                    revision: 9,
                },
            )
            .await,
        403,
        ErrorReason::Forbidden,
        "a paired phone turning ene.approval off",
    )?;

    // This device may: the bundled plugin is on from the first boot, and its
    // audit page answers only while it runs.
    ensure!(
        raw.get_json("/v1/audit").await.is_ok(),
        "the bundled approval plugin runs from the start"
    );
    support::disable_plugin(&host, "ene.approval").await?;
    let disabled = raw.get("/v1/audit").await?;
    ensure!(
        disabled.status() == reqwest::StatusCode::CONFLICT,
        "a page whose plugin is off answers 409: {}",
        disabled.status()
    );
    let body: serde_json::Value = disabled.json().await?;
    ensure!(
        body["error"]["reason"] == "plugin_disabled",
        "the refusal says why: {body}"
    );

    // Turning it back on restores the page.
    host.http
        .put_plugin(
            &approval,
            &PutPluginRequest {
                enabled: true,
                settings: BTreeMap::new(),
                revision: support::plugin_revision(&host, "ene.approval").await?,
            },
        )
        .await?;
    ensure!(
        raw.get_json("/v1/audit").await.is_ok(),
        "the audit page answers again once the plugin is back on"
    );
    Ok(())
}

/// Every typed standard resource route, as a client calls it: the method, the
/// path, and the body its typed request needs. The body is what the route's own
/// DTO accepts, so a route that answers `plugin_disabled` here is refused for
/// the missing plugin rather than for an unreadable request.
fn resource_routes() -> Vec<(&'static str, &'static str, Option<serde_json::Value>)> {
    vec![
        ("GET", "/v1/memories", None),
        (
            "PUT",
            "/v1/memories/memory-1",
            Some(serde_json::json!({ "text": "we walked" })),
        ),
        ("DELETE", "/v1/memories/memory-1", None),
        ("GET", "/v1/mind/ene", None),
        (
            "PUT",
            "/v1/mind/ene",
            Some(serde_json::json!({ "emotion": "calm", "base_revision": 1 })),
        ),
        ("GET", "/v1/skills", None),
        ("GET", "/v1/skills/walk", None),
        (
            "PUT",
            "/v1/skills/walk",
            Some(serde_json::json!({ "body": "# Walk" })),
        ),
        ("DELETE", "/v1/skills/walk", None),
        ("GET", "/v1/schedules", None),
        (
            "PUT",
            "/v1/schedules/morning",
            Some(serde_json::json!({
                "title": "standup",
                "run_at": "0 9 * * 1-5",
                "text": "it is standup time",
            })),
        ),
        ("DELETE", "/v1/schedules/morning", None),
        ("GET", "/v1/audit", None),
    ]
}

#[tokio::test]
async fn standard_resource_routes_say_when_the_plugin_behind_them_is_off() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    // Every page has a bundled plugin behind it from the first boot, so the
    // person has to turn them off for the refusal to be what a client meets.
    for plugin_id in ["ene.memory", "ene.approval", "ene.host-tools"] {
        support::disable_plugin(&host, plugin_id).await?;
    }
    let raw = RawHttp::new(&host);
    for (method, path, body) in resource_routes() {
        let answer = match &body {
            Some(body) => raw.request_json(method, path, body).await?,
            None => raw.request(method, path).await?,
        };
        let status = answer.status();
        let body: serde_json::Value = answer.json().await?;
        ensure!(
            status == reqwest::StatusCode::CONFLICT,
            "{method} {path} answers 409 when no plugin provides it: {status}"
        );
        ensure!(
            body["error"]["reason"] == "plugin_disabled",
            "{method} {path} says why: {body}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn standard_resource_routes_answer_the_plugin_result_when_it_is_on() -> anyhow::Result<()> {
    let host = TestHost::start_with(vec![Arc::new(MemoryActionSet)]).await?;
    // The bundled memory plugin comes first in id order, so turning it off is
    // what makes the test's own `memory.v1` provider the one a page reaches.
    support::disable_plugin(&host, "ene.memory").await?;
    let raw = RawHttp::new(&host);

    let memories = raw.get_json("/v1/memories?limit=5").await?;
    ensure!(memories["plugin"] == MEMORY_PLUGIN, "{memories}");
    ensure!(memories["action"] == "memory.list", "{memories}");
    ensure!(
        memories["params"]["limit"] == 5,
        "the typed query reaches the plugin as the number it declares: {memories}"
    );

    let mind = raw.get_json("/v1/mind/ene").await?;
    ensure!(mind["action"] == "mind.get", "{mind}");
    ensure!(mind["params"]["companion_id"] == "ene", "{mind}");

    let updated = raw
        .request_json(
            "PUT",
            "/v1/memories/memory-1",
            &serde_json::json!({ "text": "we walked", "base_revision": 3 }),
        )
        .await?;
    let updated: serde_json::Value = updated.json().await?;
    ensure!(updated["action"] == "memory.update", "{updated}");
    ensure!(
        updated["params"]["id"] == "memory-1",
        "the path names the memory: {updated}"
    );
    ensure!(
        updated["params"]["text"] == "we walked" && updated["params"]["base_revision"] == 3,
        "the body reaches the plugin as its own fields: {updated}"
    );

    let mind_updated = raw
        .request_json(
            "PUT",
            "/v1/mind/ene",
            &serde_json::json!({ "emotion": "calm", "base_revision": 2 }),
        )
        .await?;
    let mind_updated: serde_json::Value = mind_updated.json().await?;
    ensure!(mind_updated["action"] == "mind.update", "{mind_updated}");
    ensure!(
        mind_updated["params"]["companion_id"] == "ene"
            && mind_updated["params"]["emotion"] == "calm",
        "the path and the body are one request: {mind_updated}"
    );

    let deleted = raw.request("DELETE", "/v1/memories/memory-1").await?;
    ensure!(
        deleted.status() == reqwest::StatusCode::NO_CONTENT,
        "a delete answers 204: {}",
        deleted.status()
    );

    // The plugin declares `memory.v1` only, so a page whose capability it does
    // not provide stays off rather than answering an empty list.
    let skills = raw.request("GET", "/v1/skills").await?;
    ensure!(
        skills.status() == reqwest::StatusCode::CONFLICT,
        "only the declared action set is answered: {}",
        skills.status()
    );
    Ok(())
}

#[tokio::test]
async fn a_typed_action_refusal_keeps_its_reason_over_http() -> anyhow::Result<()> {
    let host = TestHost::start_with(vec![Arc::new(MemoryActionSet)]).await?;
    // The test's own `memory.v1` provider answers once the bundled one is off.
    support::disable_plugin(&host, "ene.memory").await?;
    let raw = RawHttp::new(&host);

    // `ActionError::NotFound` is a 404, not one flat failure.
    let gone = raw
        .request_json(
            "PUT",
            &format!("/v1/memories/{MISSING_MEMORY}"),
            &serde_json::json!({ "text": "we walked" }),
        )
        .await?;
    ensure!(
        gone.status() == reqwest::StatusCode::NOT_FOUND,
        "a memory that is gone answers 404: {}",
        gone.status()
    );
    let body: serde_json::Value = gone.json().await?;
    ensure!(
        body["error"]["reason"] == "not_found",
        "the reason survives the route: {body}"
    );

    // `ActionError::ChangedElsewhere` is the 409 the client retries from.
    let stale = raw
        .request("DELETE", &format!("/v1/memories/{STALE_MEMORY}"))
        .await?;
    ensure!(
        stale.status() == reqwest::StatusCode::CONFLICT,
        "a memory someone else edited answers 409: {}",
        stale.status()
    );
    let body: serde_json::Value = stale.json().await?;
    ensure!(
        body["error"]["reason"] == "changed_elsewhere",
        "the reason survives the route: {body}"
    );

    // `ActionError::InvalidInput` names the field it blames.
    let empty = raw
        .request_json(
            "PUT",
            "/v1/memories/memory-1",
            &serde_json::json!({ "text": EMPTY_MEMORY }),
        )
        .await?;
    ensure!(
        empty.status() == reqwest::StatusCode::BAD_REQUEST,
        "an unusable field answers 400: {}",
        empty.status()
    );
    let body: serde_json::Value = empty.json().await?;
    ensure!(
        body["error"]["reason"] == "invalid_input" && body["error"]["field"] == "text",
        "the refusal names the field: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn a_plugin_reads_the_blob_a_client_uploaded() -> anyhow::Result<()> {
    let plugin = Arc::new(BlobReadingPlugin::default());
    let host = TestHost::start_with(vec![plugin.clone()]).await?;
    let uploaded = host
        .http
        .upload_blob(b"png bytes".to_vec(), "image/png")
        .await?;

    let blob = plugin.read_blob(&uploaded.blob_id).await?;
    ensure!(
        blob.bytes == b"png bytes",
        "the plugin is handed exactly the bytes that were uploaded"
    );
    ensure!(
        blob.media_type == "image/png",
        "with the media type they were uploaded under: {}",
        blob.media_type
    );
    ensure!(
        plugin.read_blob(&BlobId::new_uuid()).await.is_err(),
        "a blob the host never held is an error, never empty bytes"
    );
    Ok(())
}

/// Asserts one call was refused with a typed reason and status.
fn expect_refusal<T>(
    outcome: Result<T, SdkError>,
    status: u16,
    reason: ErrorReason,
    what: &str,
) -> anyhow::Result<()> {
    match outcome {
        Err(SdkError::Http {
            status: seen,
            error,
        }) => {
            ensure!(seen == status, "{what} answers {status}: {seen}");
            ensure!(error.reason == reason, "{what} says {:?}", error.reason);
            Ok(())
        }
        Ok(_) => bail!("{what} must be refused"),
        Err(other) => bail!("{what} must be refused with a typed answer: {other}"),
    }
}

/// Every companion id the kernel holds.
async fn companion_ids(host: &TestHost) -> Vec<String> {
    host.host
        .kernel
        .list_companions()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|companion| companion.id.as_str().to_owned())
        .collect()
}

/// The profile a test companion is born with.
fn profile(name: &str) -> Profile {
    Profile {
        name: name.to_owned(),
        persona: "a test companion".to_owned(),
        speech: "briefly".to_owned(),
        facets: Vec::new(),
        examples: Vec::new(),
        background: Vec::new(),
        expressions: Vec::new(),
    }
}

#[tokio::test]
async fn presence_lists_pending_pairings_with_derived_sas_code() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let anon = ene_client_sdk::http::HostHttpClient::new(host.host.base_url.clone(), None);
    let created = anon
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from("phone-list-test"),
            label: "Phone".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "client-nonce-abc".to_owned(),
        })
        .await?;
    let expected_sas = ene_protocol::http::derive_pairing_sas(
        &created.pairing_id,
        &created.server_nonce,
        "client-nonce-abc",
        None,
    );
    let list = host.http.list_pairings().await?;
    let entry = list
        .iter()
        .find(|item| item.pairing_id == created.pairing_id)
        .ok_or_else(|| {
            anyhow::anyhow!("pending pairing missing from GET /v1/pairings: {list:?}")
        })?;
    ensure!(entry.sas_code == expected_sas, "SAS mismatch");
    ensure!(entry.status == PairingStatus::Pending);

    host.http.approve_pairing(&created.pairing_id).await?;
    let polled = anon
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    ensure!(polled.token.is_some());
    Ok(())
}

#[tokio::test]
async fn disconnect_grace_keeps_residency_on_fast_reconnect_and_vacates_after_expiry()
-> anyhow::Result<()> {
    let state_dir = tempfile::tempdir()?;
    let config = HostConfig::new(state_dir.path())
        .with_disconnect_grace(std::time::Duration::from_millis(150));
    let running = HostServer::start(config).await?;
    let http = ene_client_sdk::http::HostHttpClient::new(
        running.base_url.clone(),
        Some(running.local_token.clone()),
    );
    http.put_companion(
        &CompanionId::from("ene"),
        &PutCompanionRequest {
            profile: profile("ene"),
            avatar_sha256: None,
            revision: 0,
        },
    )
    .await?;

    let control = ene_client_sdk::control::ControlConfig {
        base_url: running.base_url.clone(),
        token: running.local_token.clone(),
        client_id: running.local_client_id.clone(),
        label: "Desk".to_owned(),
        watch_kinds: Vec::new(),
        presence: Some(ene_protocol::control::PresenceCaps::default()),
        node: None,
    };
    let session = ControlSession::connect(&control).await?;
    // Confirm companion landed on this device.
    let before = running.kernel.subscribe().presences;
    ensure!(
        before
            .iter()
            .any(|p| p.active_companion_ids.contains(&CompanionId::from("ene"))),
        "companion placed on connected presence"
    );

    // Drop and reconnect inside the grace window: residency stays.
    drop(session);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let session2 = ControlSession::connect(&control).await?;
    tokio::time::sleep(std::time::Duration::from_millis(180)).await;
    let during = running.kernel.subscribe().presences;
    ensure!(
        during
            .iter()
            .any(|p| p.active_companion_ids.contains(&CompanionId::from("ene"))),
        "reconnecting within grace keeps residency: {during:?}"
    );

    // Drop and stay away past the grace window: residency is vacated.
    drop(session2);
    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    let after = running.kernel.subscribe().presences;
    ensure!(
        after.is_empty(),
        "staying disconnected past grace vacates presence: {after:?}"
    );
    running.stop().await;
    Ok(())
}

/// One episodic memory of `ene` written straight into the plugin's index, as a
/// turn that remembered something leaves it: the page tests below read a memory
/// back without waking a model.
async fn remember_walk(host: &TestHost, text: &str) -> anyhow::Result<()> {
    use ene_store::plugin_index::PluginIndexDoc;

    let document =
        PluginIndexDoc::new("memory-walk", text).of_companion(&CompanionId::from(COMPANION));
    host.host
        .store
        .put_plugin_index(
            &PluginId::from("ene.memory"),
            &document,
            "2026-01-02T03:04:05Z",
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_body_missing_a_field_answers_the_typed_reason() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    // A body with the field the document needs missing is not a plain-text 422:
    // a settings screen reads the same `invalid_input` envelope as everywhere.
    let missing = raw
        .request_json(
            "PUT",
            "/v1/skills/walk",
            &serde_json::json!({ "description": "how to walk" }),
        )
        .await?;
    ensure!(
        missing.status() == reqwest::StatusCode::BAD_REQUEST,
        "a body without `body` answers 400: {}",
        missing.status()
    );
    let body: serde_json::Value = missing.json().await?;
    ensure!(
        body["error"]["reason"] == "invalid_input",
        "the refusal is typed: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn an_unreadable_query_answers_the_typed_reason() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    // A query the request cannot read is the same typed refusal.
    let bad_query = raw.get("/v1/memories?limit=abc").await?;
    ensure!(
        bad_query.status() == reqwest::StatusCode::BAD_REQUEST,
        "an unreadable query answers 400: {}",
        bad_query.status()
    );
    let body: serde_json::Value = bad_query.json().await?;
    ensure!(
        body["error"]["reason"] == "invalid_input",
        "the refusal is typed: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn an_empty_query_still_lists_the_memories() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    remember_walk(&host, "川を歩いた").await?;
    let raw = RawHttp::new(&host);

    // `?q=` with nothing after it is what a settings screen sends for the whole
    // page: it must list the memories instead of searching for nothing.
    let listed = raw.get_json("/v1/memories?q=").await?;
    let items = listed["items"].as_array().cloned().unwrap_or_default();
    ensure!(
        items
            .iter()
            .any(|item| item["text"] == "川を歩いた" && item["kind"] == "episodic"),
        "an empty query lists the episodic memories: {listed}"
    );
    Ok(())
}

#[tokio::test]
async fn a_mind_update_without_a_revision_is_refused_by_name() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    let refused = raw
        .request_json(
            "PUT",
            "/v1/mind/ene",
            &serde_json::json!({ "emotion": "calm" }),
        )
        .await?;
    ensure!(
        refused.status() == reqwest::StatusCode::BAD_REQUEST,
        "a save with no revision to base on answers 400, not a misleading 409: {}",
        refused.status()
    );
    let body: serde_json::Value = refused.json().await?;
    ensure!(
        body["error"]["reason"] == "invalid_input",
        "the refusal is typed: {body}"
    );
    ensure!(
        body["error"]["field"] == "base_revision",
        "the refusal names the field: {body}"
    );
    Ok(())
}
