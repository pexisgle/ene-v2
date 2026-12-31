//! The `/v1/*` surface: the device token and its roles, pairing, blobs and
//! avatars, connections and settings, the plugin pages, the backup and the
//! origin guard.
//!
//! A route `ene-client-sdk` does not wrap is driven with a raw authenticated
//! request, so a route that exists but answers the wrong shape fails here too.

mod support;

use anyhow::{Context as _, ensure};
use ene_client_sdk::control::ControlSession;
use ene_domain::id::{
    ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId,
};
use ene_domain::types::{ClientRole, ErrorReason};
use ene_host::{HostConfig, HostServer};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::OnCompanionDeletedInput;
use ene_plugin_abi::host::{BoxFuture, Extension, HostPlugin};
use ene_protocol::control::{ServerControlMessage, StateSettingsPayload};
use ene_protocol::http::{
    CreatePairingRequest, PairingStatus, PutCompanionRequest, PutConnectionRequest,
    PutHostSettingsRequest,
};
use ene_store::CoreStore;
use ene_store::credentials::SecretStore;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use support::{
    COMPANION, LOCAL_CLIENT, Model, RawHttp, TestHost, companion, companion_ids,
    connection_settings, create_pairing, disable_plugin, pair_device, parked_tokens, profile,
    refusal, set_plugin, settings_frame, test_plugin, wait_for,
};

#[tokio::test]
async fn every_route_needs_a_device_token_and_its_role() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let node_token = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let anonymous = RawHttp::anonymous(&host);
    let node = RawHttp::with_token(&host, &node_token);

    // `/v1/health` is the one open route, and `GET /` is reserved for the web
    // client.
    let health = anonymous.get_json("/v1/health").await?;
    ensure!(health["supported_versions"] == json!([1]), "{health}");
    ensure!(
        anonymous.send("GET", "/").await?.status() == 404,
        "`GET /` is no route"
    );
    refusal(
        RawHttp::with_token(&host, "not-a-token")
            .send("GET", "/v1/clients")
            .await?,
    )
    .await?
    .expect(401, ErrorReason::Unauthorized, "an unknown token")?;

    for (method, path) in presence_routes() {
        let what = format!("{method} {path}");
        refusal(anonymous.send(method, path).await?).await?.expect(
            401,
            ErrorReason::Unauthorized,
            &what,
        )?;
        refusal(node.send(method, path).await?).await?.expect(
            403,
            ErrorReason::Forbidden,
            &what,
        )?;
    }

    // The blob routes serve both roles: a node uploads, but still needs its
    // token to reach them.
    for (method, path) in [("POST", "/v1/blobs"), ("GET", "/v1/blobs/abc")] {
        refusal(anonymous.send(method, path).await?).await?.expect(
            401,
            ErrorReason::Unauthorized,
            path,
        )?;
    }
    ensure!(
        host.with_token(&node_token)
            .upload_blob(vec![1, 2, 3], "image/png")
            .await
            .is_ok(),
        "a node may still upload a blob"
    );
    Ok(())
}

/// Every route only a paired `presence` device may reach.
fn presence_routes() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GET", "/v1/pairings"),
        ("DELETE", "/v1/pairings/pair_1"),
        ("POST", "/v1/pairings/pair_1/approve"),
        ("GET", "/v1/clients"),
        ("DELETE", "/v1/clients/phone"),
        ("GET", "/v1/nodes"),
        ("PUT", "/v1/nodes/phone"),
        ("PUT", "/v1/companions/ene"),
        ("DELETE", "/v1/companions/ene"),
        ("POST", "/v1/companions/ene/call"),
        ("POST", "/v1/companions/ene/dismiss"),
        ("PUT", "/v1/avatars"),
        ("GET", "/v1/avatars/abc"),
        ("POST", "/v1/chat/send"),
        ("POST", "/v1/stimuli"),
        ("POST", "/v1/utterances/abc/stop"),
        ("POST", "/v1/turns/abc/stop"),
        ("GET", "/v1/history"),
        ("POST", "/v1/history/erase"),
        ("PUT", "/v1/connections/mock"),
        ("DELETE", "/v1/connections/mock"),
        ("POST", "/v1/connections/mock/probe"),
        ("PUT", "/v1/models/assignments"),
        ("GET", "/v1/usage"),
        ("GET", "/v1/providers/mock/models"),
        ("GET", "/v1/plugins"),
        ("PUT", "/v1/plugins/ene.providers"),
        ("POST", "/v1/plugins/ene.providers/action"),
        ("DELETE", "/v1/plugins/ene.providers/data"),
        ("GET", "/v1/settings/host"),
        ("PUT", "/v1/settings/host"),
        ("POST", "/v1/backup"),
        ("GET", "/v1/memories"),
        ("PUT", "/v1/memories/memory-1"),
        ("DELETE", "/v1/memories/memory-1"),
        ("GET", "/v1/mind/ene"),
        ("PUT", "/v1/mind/ene"),
        ("GET", "/v1/skills"),
        ("GET", "/v1/skills/walk"),
        ("PUT", "/v1/skills/walk"),
        ("DELETE", "/v1/skills/walk"),
        ("GET", "/v1/schedules"),
        ("PUT", "/v1/schedules/morning"),
        ("DELETE", "/v1/schedules/morning"),
        ("GET", "/v1/audit"),
    ]
}

#[tokio::test]
async fn a_pairing_shows_one_code_on_both_screens_and_hands_its_token_out_once()
-> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let applied = RawHttp::anonymous(&host)
        .send_json_ok(
            "POST",
            "/v1/pairings",
            &json!({
                "client_id": "phone",
                "label": "Phone",
                "roles": ["presence"],
                "client_nonce": "phone-nonce",
            }),
        )
        .await?;
    ensure!(
        applied.get("code").is_none(),
        "the verification code never travels over HTTP: {applied}"
    );
    let pairing_id = applied["pairing_id"].as_str().context("the id")?;
    let server_nonce = applied["server_nonce"].as_str().context("the nonce")?;
    let secret = applied["secret"].as_str().context("the secret")?;

    // The code is derived, never stored: this device derives the same one the
    // phone does from the same two nonces and the application id.
    let listed = host.http.list_pairings().await?;
    let waiting = listed
        .iter()
        .find(|item| item.pairing_id == pairing_id)
        .context("the waiting application is listed for this device")?;
    ensure!(
        waiting.sas_code
            == ene_protocol::http::derive_pairing_sas(
                pairing_id,
                server_nonce,
                "phone-nonce",
                None
            ),
        "both screens derive one code, got {}",
        waiting.sas_code
    );
    ensure!(waiting.status == PairingStatus::Pending, "{waiting:?}");

    let anonymous = host.anonymous();
    let waiting = anonymous.poll_pairing(pairing_id, secret).await?;
    ensure!(
        waiting.status == PairingStatus::Pending && waiting.token.is_none(),
        "no token before approval: {waiting:?}"
    );
    host.http.approve_pairing(pairing_id).await?;
    // Whoever only knows the application id gets nothing, and takes nothing away
    // from the device that holds the secret.
    match anonymous.poll_pairing(pairing_id, "not-the-secret").await {
        Err(ene_client_sdk::SdkError::Http { status, error }) => ensure!(
            status == 401 && error.reason == ErrorReason::Unauthorized,
            "a wrong claim secret is unauthorized: {error:?}"
        ),
        other => anyhow::bail!("a wrong claim secret must be refused: {other:?}"),
    }
    let token = anonymous
        .poll_pairing(pairing_id, secret)
        .await?
        .token
        .context("the token is handed out once")?;
    let again = anonymous.poll_pairing(pairing_id, secret).await?;
    ensure!(
        again.status == PairingStatus::Consumed && again.token.is_none(),
        "the token is never repeated: {again:?}"
    );
    ensure!(
        parked_tokens(&host)?.is_empty(),
        "a collected token leaves no file behind"
    );
    ensure!(
        host.with_token(&token)
            .list_clients()
            .await?
            .iter()
            .any(|client| client.client_id.as_str() == "phone"),
        "the paired device is listed"
    );

    // A remote device may never apply for this device's own id: that is how it
    // would inherit the local authority the backup route requires.
    let impostor = host
        .anonymous()
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from(LOCAL_CLIENT),
            label: "Impostor".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "impostor-nonce".to_owned(),
        })
        .await;
    match impostor {
        Err(ene_client_sdk::SdkError::Http { status, error }) => ensure!(
            status == 403 && error.reason == ErrorReason::Forbidden,
            "an application for the local id is forbidden: {error:?}"
        ),
        other => anyhow::bail!("the local client id must be refused: {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_cancelled_pairing_hands_out_no_token_and_keeps_no_token_file() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let waiting = create_pairing(
        &host,
        "tablet",
        vec![ClientRole::Presence, ClientRole::Node],
    )
    .await?;
    host.http.cancel_pairing(&waiting.pairing_id).await?;
    let polled = host
        .anonymous()
        .poll_pairing(&waiting.pairing_id, &waiting.secret)
        .await?;
    ensure!(
        polled.status == PairingStatus::Cancelled && polled.token.is_none(),
        "a cancelled application never hands out a token: {polled:?}"
    );
    ensure!(
        polled.roles.contains(&ClientRole::Node),
        "the roles the device asked for are echoed back: {polled:?}"
    );

    // An application cancelled after it was approved takes its parked token
    // with it, so a cancelled pairing leaves nothing usable on disk.
    let approved = create_pairing(&host, "phone", vec![ClientRole::Presence]).await?;
    host.http.approve_pairing(&approved.pairing_id).await?;
    ensure!(
        parked_tokens(&host)?.len() == 1,
        "an approved pairing parks its token for the device"
    );
    host.http.cancel_pairing(&approved.pairing_id).await?;
    ensure!(
        parked_tokens(&host)?.is_empty(),
        "a cancelled pairing keeps no token file"
    );
    Ok(())
}

#[tokio::test]
async fn a_blob_round_trips_at_its_limit_and_one_byte_more_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let limit = ene_host::blobs::MAX_BLOB_BYTES;
    let stored = host
        .http
        .upload_blob(vec![0x7f_u8; limit], "video/mp4")
        .await?;
    ensure!(
        host.http.download_blob(&stored.blob_id).await?.len() == limit,
        "a blob of exactly the documented maximum comes back as it went in"
    );
    let refused = RawHttp::local(&host)
        .send_bytes("POST", "/v1/blobs", "video/mp4", vec![0x7f_u8; limit + 1])
        .await?;
    ensure!(
        refused.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        "one byte over the maximum is refused: {}",
        refused.status()
    );
    Ok(())
}

#[tokio::test]
async fn an_avatar_round_trips_and_a_companion_wears_it() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);
    // Well over the 2 MiB body Axum buffers by default, so the avatar store's
    // own bound is what decides.
    let bytes = vec![0x5a_u8; 3 * 1024 * 1024];
    let stored: Value = raw
        .send_bytes("PUT", "/v1/avatars", "model/gltf-binary", bytes.clone())
        .await?
        .json()
        .await?;
    let sha256 = stored["sha256"].as_str().context("the digest")?.to_owned();
    ensure!(sha256.len() == 64, "an avatar is named by its SHA-256");
    ensure!(
        raw.get_bytes(&format!("/v1/avatars/{sha256}")).await? == bytes,
        "the avatar comes back as it went in"
    );
    ensure!(
        raw.send("GET", &format!("/v1/avatars/{}", "0".repeat(64)))
            .await?
            .status()
            == reqwest::StatusCode::NOT_FOUND,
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
        !left.contains(&"shizuku".to_owned()) && left.contains(&COMPANION.to_owned()),
        "deleting a companion is idempotent and leaves the bundled one: {left:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_node_cannot_read_another_nodes_blob() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let owner = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let node = RawHttp::with_token(&host, &owner);
    let uploaded = node
        .send_bytes("POST", "/v1/blobs", "image/png", b"private".to_vec())
        .await?
        .json::<Value>()
        .await?;
    let path = format!(
        "/v1/blobs/{}",
        uploaded["blob_id"].as_str().unwrap_or_default()
    );
    ensure!(
        node.get_bytes(&path).await? == b"private",
        "a node reads the blob it uploaded"
    );
    let stranger = RawHttp::with_token(
        &host,
        &pair_device(&host, "beagle", vec![ClientRole::Node]).await?,
    );
    refusal(stranger.send("GET", &path).await?).await?.expect(
        403,
        ErrorReason::Forbidden,
        "another node reading the blob",
    )?;
    Ok(())
}

#[tokio::test]
async fn saving_a_connection_without_its_key_keeps_the_secret() -> anyhow::Result<()> {
    let model = Model::start(Vec::new()).await?;
    let host = TestHost::start().await?;
    let connection = ConnectionId::from("mock");
    let save = async |name: &str, key: Option<&str>, revision: u64| {
        host.http
            .put_connection(
                &connection,
                &PutConnectionRequest {
                    display_name: name.to_owned(),
                    provider: PluginId::from("ene.providers"),
                    settings: connection_settings(&model.base_url, key),
                    revision,
                },
            )
            .await
    };
    save("Mock provider", Some("sk-kept-secret"), 0).await?;
    // A rename carries no `api_key`, as a screen that never saw the key saves
    // it: the slot the key lives under must survive, or the key is stranded.
    save("Renamed provider", None, 1).await?;
    let check = host.http.probe_connection(&connection).await?;
    ensure!(check.ok, "the connection still answers: {check:?}");
    ensure!(
        model.last_key().as_deref() == Some("sk-kept-secret"),
        "the probe still carries the key the person saved: {:?}",
        model.last_key()
    );
    Ok(())
}

#[tokio::test]
async fn the_settings_frame_carries_what_was_saved_and_no_secret() -> anyhow::Result<()> {
    let model = Model::start(Vec::new()).await?;
    let host = TestHost::start().await?;
    let connection = ConnectionId::from("mock");
    host.http
        .put_connection(
            &connection,
            &PutConnectionRequest {
                display_name: "Mock provider".to_owned(),
                provider: PluginId::from("ene.providers"),
                settings: connection_settings(&model.base_url, Some("sk-shown-secret")),
                revision: 0,
            },
        )
        .await?;
    support::assign(&host.http, &["language"]).await?;
    let catalogue = RawHttp::local(&host)
        .get_json("/v1/providers/mock/models")
        .await?;
    ensure!(
        catalogue["models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|model| model["id"] == "mock-model")),
        "the provider catalogue is read over HTTP: {catalogue}"
    );
    let check = host.http.probe_connection(&connection).await?;
    ensure!(
        check.ok && !check.checked_at.is_empty(),
        "the probe answers and is stamped: {check:?}"
    );

    let mut desk = ControlSession::connect(&host.desk()).await?;
    let StateSettingsPayload {
        connections,
        model_assignments,
        plugins,
        last_checks,
    } = settings_frame(&mut desk).await?;
    ensure!(
        connections
            .iter()
            .any(|saved| saved.connection_id == connection && saved.display_name == "Mock provider"),
        "the connection is in the settings frame: {connections:?}"
    );
    ensure!(
        connections
            .iter()
            .all(|saved| saved.settings.get("api_key") == Some(&Value::Null)),
        "a saved key shows as null and no secret is handed back: {connections:?}"
    );
    ensure!(
        model_assignments
            .iter()
            .any(|entry| entry.slot == "language" && entry.model == "mock-model"),
        "the assignment is in the settings frame: {model_assignments:?}"
    );
    ensure!(
        last_checks
            .iter()
            .any(|kept| kept.connection_id == connection),
        "the probe is kept as the connection's last check: {last_checks:?}"
    );
    ensure!(
        plugins
            .iter()
            .any(|plugin| plugin.plugin_id == PluginId::from("ene.providers")),
        "the plugin list is in the settings frame: {plugins:?}"
    );

    // A key the person empties is gone from the frame rather than shown as null.
    host.http
        .put_connection(
            &connection,
            &PutConnectionRequest {
                display_name: "Mock provider".to_owned(),
                provider: PluginId::from("ene.providers"),
                settings: connection_settings(&model.base_url, Some("")),
                revision: 1,
            },
        )
        .await?;
    let emptied = settings_frame(&mut desk).await?.connections;
    ensure!(
        emptied
            .iter()
            .find(|saved| saved.connection_id == connection)
            .is_some_and(|saved| !saved.settings.contains_key("api_key")),
        "an emptied key does not show at all: {emptied:?}"
    );

    host.http.delete_connection(&connection).await?;
    let gone = RawHttp::local(&host)
        .send("GET", "/v1/providers/mock/models")
        .await?;
    ensure!(!gone.status().is_success(), "a deleted connection is gone");
    Ok(())
}

#[tokio::test]
async fn host_settings_read_save_and_refuse_a_bad_or_stale_value() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let defaults = host.http.host_settings().await?;
    ensure!(
        !defaults.timezone.trim().is_empty()
            && defaults.revision == 0
            && !defaults.lan_direct_enabled,
        "a fresh host names its timezone and opens no LAN port: {defaults:?}"
    );
    host.http
        .put_host_settings(&PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: true,
            revision: 0,
        })
        .await?;
    let saved = host.http.host_settings().await?;
    ensure!(
        saved.timezone == "Asia/Tokyo" && saved.lan_direct_enabled && saved.revision == 1,
        "the save took: {saved:?}"
    );

    let raw = RawHttp::local(&host);
    let bad = refusal(
        raw.send_json(
            "PUT",
            "/v1/settings/host",
            &json!({ "timezone": "Mars/Olympus_Mons", "lan_direct_enabled": true, "revision": 1 }),
        )
        .await?,
    )
    .await?;
    bad.expect(400, ErrorReason::InvalidInput, "an unknown timezone")?;
    ensure!(
        bad.error.field.as_deref() == Some("timezone"),
        "the refused field is named: {:?}",
        bad.error.field
    );
    refusal(
        raw.send_json(
            "PUT",
            "/v1/settings/host",
            &json!({ "timezone": "UTC", "lan_direct_enabled": false, "revision": 0 }),
        )
        .await?,
    )
    .await?
    .expect(
        409,
        ErrorReason::ChangedElsewhere,
        "a save from a stale screen",
    )?;
    ensure!(
        host.http.host_settings().await?.timezone == "Asia/Tokyo",
        "the refused saves changed nothing"
    );
    Ok(())
}

#[tokio::test]
async fn a_backup_is_written_only_for_the_local_device() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let target = tempfile::tempdir()?;
    let path = target.path().join("ene.sqlite");
    let written = host
        .http
        .backup(&ene_protocol::http::BackupRequest {
            path: path.display().to_string(),
        })
        .await?;
    ensure!(
        written.bytes > 0 && std::fs::metadata(&path)?.len() == written.bytes,
        "the snapshot is as long as the answer says: {written:?}"
    );
    // A snapshot is worth nothing unless it opens: the copy holds what the
    // running host holds.
    ensure!(
        CoreStore::open(target.path())
            .await?
            .list_companions()
            .await?
            .iter()
            .any(|listed| listed.id.as_str() == COMPANION),
        "the snapshot opens as a store and holds the companions"
    );

    let phone = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let refused_path = target.path().join("from-the-phone.sqlite");
    refusal(
        RawHttp::with_token(&host, &phone)
            .send_json(
                "POST",
                "/v1/backup",
                &json!({ "path": refused_path.display().to_string() }),
            )
            .await?,
    )
    .await?
    .expect(
        403,
        ErrorReason::Forbidden,
        "a paired phone taking a backup",
    )?;
    ensure!(!refused_path.exists(), "a refused backup writes no file");

    let empty = refusal(
        RawHttp::local(&host)
            .send_json("POST", "/v1/backup", &json!({ "path": "   " }))
            .await?,
    )
    .await?;
    empty.expect(400, ErrorReason::InvalidInput, "an empty path")?;
    ensure!(
        empty.error.field.as_deref() == Some("path"),
        "the refused field is named: {:?}",
        empty.error.field
    );
    Ok(())
}

#[tokio::test]
async fn turning_the_approval_plugin_off_takes_local_authorization() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let phone = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    // The guard answers before the revision is looked at, so a paired presence
    // can neither bypass it nor use it to probe which plugins exist.
    refusal(
        RawHttp::with_token(&host, &phone)
            .send_json(
                "PUT",
                "/v1/plugins/ene.approval",
                &json!({ "enabled": false, "settings": {}, "revision": 9 }),
            )
            .await?,
    )
    .await?
    .expect(403, ErrorReason::Forbidden, "a phone turning approval off")?;

    let raw = RawHttp::local(&host);
    ensure!(
        raw.get_json("/v1/audit").await.is_ok(),
        "the bundled approval plugin runs from the start"
    );
    disable_plugin(&host, "ene.approval").await?;
    let disabled = raw.send("GET", "/v1/audit").await?;
    ensure!(
        disabled.status() == reqwest::StatusCode::CONFLICT,
        "a page whose plugin is off answers 409: {}",
        disabled.status()
    );
    let body: Value = disabled.json().await?;
    ensure!(
        body["error"]["reason"] == "plugin_disabled",
        "the refusal says why: {body}"
    );
    set_plugin(&host, "ene.approval", true, BTreeMap::new()).await?;
    ensure!(
        raw.get_json("/v1/audit").await.is_ok(),
        "the audit page answers again once the plugin is back on"
    );
    Ok(())
}

/// One call a client can make that this host must refuse: the method, the path,
/// the body, the status, the reason and the field it blames.
type Refused = (
    &'static str,
    String,
    Option<Value>,
    u16,
    ErrorReason,
    Option<&'static str>,
);

fn refusals() -> Vec<Refused> {
    let stop = |kind: &str| format!("/v1/{kind}/{}/stop", UtteranceId::new_uuid());
    vec![
        (
            "POST",
            stop("utterances"),
            None,
            404,
            ErrorReason::NotFound,
            None,
        ),
        (
            "POST",
            format!("/v1/turns/{}/stop", TurnId::new_uuid()),
            None,
            404,
            ErrorReason::NotFound,
            None,
        ),
        (
            "GET",
            format!("/v1/history?before={}&limit=10", MessageId::new_uuid()),
            None,
            410,
            ErrorReason::CursorGone,
            None,
        ),
        (
            "PUT",
            "/v1/models/assignments".to_owned(),
            Some(json!({ "assignments": [{
                "slot": "language", "connection_id": "gone", "model": "ghost",
                "settings": {}, "revision": 0,
            }] })),
            404,
            ErrorReason::NotFound,
            None,
        ),
        (
            "GET",
            "/v1/memories?limit=abc".to_owned(),
            None,
            400,
            ErrorReason::InvalidInput,
            Some("query"),
        ),
        (
            "PUT",
            "/v1/skills/walk".to_owned(),
            Some(json!({ "description": "how to walk" })),
            400,
            ErrorReason::InvalidInput,
            Some("body"),
        ),
        (
            "GET",
            "/v1/skills/missing".to_owned(),
            None,
            404,
            ErrorReason::NotFound,
            None,
        ),
        (
            "PUT",
            "/v1/memories/memory-1".to_owned(),
            Some(json!({ "importance": 99 })),
            400,
            ErrorReason::InvalidInput,
            Some("importance"),
        ),
        (
            "PUT",
            "/v1/mind/ene".to_owned(),
            Some(json!({ "emotion": "calm" })),
            400,
            ErrorReason::InvalidInput,
            Some("base_revision"),
        ),
        (
            "POST",
            "/v1/plugins/ene.providers/action".to_owned(),
            Some(json!({ "action": "nothing", "params": {} })),
            503,
            ErrorReason::Unavailable,
            None,
        ),
    ]
}

#[tokio::test]
async fn every_refusal_is_typed_and_names_what_it_blames() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);
    for (method, path, body, status, reason, field) in refusals() {
        let what = format!("{method} {path}");
        let answer = match &body {
            Some(body) => raw.send_json(method, &path, body).await?,
            None => raw.send(method, &path).await?,
        };
        let refused = refusal(answer).await?;
        refused.expect(status, reason, &what)?;
        ensure!(
            refused.error.field.as_deref() == field,
            "{what} blames {:?}, not {field:?}",
            refused.error.field
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_node_is_paused_and_resumed_at_its_revision() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let nodes = host.http.list_nodes().await?;
    let local = nodes
        .iter()
        .find(|node| node.client_id.as_str() == LOCAL_CLIENT)
        .with_context(|| format!("this device is a node: {nodes:?}"))?;
    ensure!(local.enabled, "a freshly paired node takes calls");
    host.http
        .set_node_enabled(&local.client_id, false, local.revision)
        .await?;
    ensure!(
        host.http
            .list_nodes()
            .await?
            .iter()
            .any(|node| node.client_id == local.client_id && !node.enabled),
        "the node is paused"
    );
    refusal(
        RawHttp::local(&host)
            .send_json(
                "PUT",
                &format!("/v1/nodes/{LOCAL_CLIENT}"),
                &json!({ "enabled": true, "revision": local.revision }),
            )
            .await?,
    )
    .await?
    .expect(409, ErrorReason::ChangedElsewhere, "a stale node switch")?;
    Ok(())
}

#[tokio::test]
async fn the_bundled_plugins_start_on_and_a_stale_switch_loses() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);
    let listed = raw.get_json("/v1/plugins").await?;
    for plugin_id in [
        "ene.providers",
        "ene.memory",
        "ene.approval",
        "ene.perception",
        "ene.host-tools",
    ] {
        ensure!(
            listed["plugins"].as_array().is_some_and(|plugins| plugins
                .iter()
                .any(|plugin| plugin["plugin_id"] == plugin_id && plugin["enabled"] == true)),
            "{plugin_id} is listed and on: {listed}"
        );
    }

    let revision = support::plugin_revision(&host, "ene.providers").await?;
    set_plugin(&host, "ene.providers", true, BTreeMap::new()).await?;
    refusal(
        raw.send_json(
            "PUT",
            "/v1/plugins/ene.providers",
            &json!({ "enabled": false, "settings": {}, "revision": revision }),
        )
        .await?,
    )
    .await?
    .expect(409, ErrorReason::ChangedElsewhere, "a stale plugin switch")?;
    ensure!(
        raw.get_json("/v1/plugins").await?["plugins"]
            .as_array()
            .is_some_and(|plugins| plugins
                .iter()
                .any(|plugin| plugin["plugin_id"] == "ene.providers" && plugin["enabled"] == true)),
        "the plugin the person left on stays on"
    );

    // Erasing a plugin's data is scoped to one companion when the query names it.
    raw.send_ok("DELETE", "/v1/plugins/ene.providers/data")
        .await?;
    raw.send_ok(
        "DELETE",
        &format!("/v1/plugins/ene.providers/data?companion_id={COMPANION}"),
    )
    .await?;
    refusal(raw.send("DELETE", "/v1/plugins/nope/data").await?)
        .await?
        .expect(404, ErrorReason::NotFound, "an unknown plugin")?;
    Ok(())
}

#[tokio::test]
async fn the_guard_echoes_a_listed_origin_and_refuses_the_rest() -> anyhow::Result<()> {
    const APP: &str = "https://app.example.com";
    let temp = tempfile::tempdir()?;
    let config = HostConfig::new(temp.path())
        .with_secrets(SecretStore::memory())
        .with_guard(Vec::new(), vec![APP.to_owned()]);
    let host = HostServer::start(config).await?;
    let base = host.base_url.as_str().to_owned();

    let allowed = guarded(
        &base,
        "OPTIONS",
        "v1/clients",
        &[("origin", APP.to_owned())],
    )
    .await?;
    ensure!(
        allowed.status().is_success(),
        "an allowed preflight succeeds: {}",
        allowed.status()
    );
    ensure!(
        allowed
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok())
            == Some(APP),
        "the allowed origin is echoed exactly, never as a wildcard"
    );
    ensure!(
        allowed
            .headers()
            .get("access-control-allow-credentials")
            .and_then(|value| value.to_str().ok())
            == Some("true"),
        "a preflight carries the same credentials flag as a real answer"
    );

    let answered = guarded(&base, "GET", "v1/health", &[("origin", APP.to_owned())]).await?;
    ensure!(
        answered
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok())
            == Some(APP),
        "the page of an allowed origin may read a real answer too"
    );

    // A browser sends at most one `Origin`; two must not let the caller pick
    // which one it is judged by. `0.0.0.0` is what a browser resolving a
    // hostile name reaches this host as, so it is neither loopback nor origin.
    let port = host.addr.port();
    for (what, method, path, headers) in [
        (
            "an unlisted origin",
            "OPTIONS",
            "v1/clients",
            vec![("origin", "https://evil.example.com".to_owned())],
        ),
        (
            "a request naming another host",
            "GET",
            "v1/health",
            vec![("host", "evil.example.com".to_owned())],
        ),
        (
            "two origins",
            "GET",
            "v1/health",
            vec![
                ("origin", APP.to_owned()),
                ("origin", "https://evil.example.com".to_owned()),
            ],
        ),
        (
            "`Host: 0.0.0.0`",
            "GET",
            "v1/health",
            vec![("host", format!("0.0.0.0:{port}"))],
        ),
        (
            "`Origin: http://0.0.0.0`",
            "GET",
            "v1/health",
            vec![("origin", format!("http://0.0.0.0:{port}"))],
        ),
    ] {
        let answer = guarded(&base, method, path, &headers).await?;
        ensure!(
            answer.status() == reqwest::StatusCode::FORBIDDEN,
            "{what} is refused: {}",
            answer.status()
        );
    }
    host.stop().await;
    Ok(())
}

/// One request to the guarded host, as a browser writes it.
async fn guarded(
    base: &str,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
) -> anyhow::Result<reqwest::Response> {
    let mut request = reqwest::Client::new().request(
        reqwest::Method::from_bytes(method.as_bytes())?,
        format!("{base}{path}"),
    );
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    Ok(request.send().await?)
}

#[tokio::test]
async fn a_deleted_companion_is_announced_even_when_a_plugin_does_not_confirm() -> anyhow::Result<()>
{
    let host = TestHost::start_with(vec![Arc::new(UnconfirmedDelete)]).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    settings_frame(&mut desk).await?;

    // The plugin never confirms, so the route answers the typed partial-erase
    // error even though the companion is gone.
    refusal(
        RawHttp::local(&host)
            .send("DELETE", &format!("/v1/companions/{COMPANION}"))
            .await?,
    )
    .await?
    .expect(
        500,
        ErrorReason::PartialEraseFailed,
        "a deletion without every confirmation",
    )?;

    // The other devices are told what is left, instead of keeping a companion
    // that no longer exists.
    wait_for(&mut desk, |message| {
        matches!(
            message,
            ServerControlMessage::StateCompanions { companions }
                if companions
                    .iter()
                    .all(|listed| listed.companion_id != companion())
        )
    })
    .await?;
    Ok(())
}

/// A plugin that never confirms a companion deletion.
#[derive(Debug)]
struct UnconfirmedDelete;

impl HostPlugin for UnconfirmedDelete {
    fn descriptor(&self) -> PluginDescriptor {
        test_plugin(
            "test.unconfirmed",
            vec![HookSubscription {
                event: HookEvent::OnCompanionDeleted,
                kinds: Vec::new(),
                critical: false,
                priority: 0,
                timeout_ms: 1_000,
            }],
        )
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }
}

impl Extension for UnconfirmedDelete {
    fn on_companion_deleted(
        &self,
        _input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("this plugin never confirms")) })
    }
}

#[tokio::test]
async fn config_persists_to_config_json_survives_restart_and_refuses_external_clobber()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let state_dir = temp.path().to_path_buf();
    let config_path = state_dir.join("config.json");
    let secrets = SecretStore::file(state_dir.join("private/credentials.json"));

    // Boot #1: save host settings, a connection with an API key, a model
    // assignment, and a plugin switch via HTTP.
    let first = HostServer::start(
        HostConfig::new(&state_dir)
            .with_secrets(secrets.clone())
            .with_assets(support::assets()),
    )
    .await?;
    let http = ene_client_sdk::HostHttpClient::new(
        first.base_url.clone(),
        Some(first.local_token.clone()),
    );

    http.put_host_settings(&PutHostSettingsRequest {
        timezone: "Asia/Tokyo".to_owned(),
        lan_direct_enabled: true,
        revision: 0,
    })
    .await?;
    http.put_connection(
        &ConnectionId::from("cloud"),
        &PutConnectionRequest {
            display_name: "Cloud OpenAI".to_owned(),
            provider: PluginId::from("ene.providers"),
            settings: connection_settings("https://api.example.invalid", Some("sk-super-secret")),
            revision: 0,
        },
    )
    .await?;
    http.put_model_assignments(&ene_protocol::http::PutModelAssignmentsRequest {
        assignments: vec![ene_protocol::control::ModelAssignmentEntry {
            slot: "language".to_owned(),
            connection_id: ConnectionId::from("cloud"),
            model: "gpt-5".to_owned(),
            settings: Default::default(),
            revision: 0,
        }],
    })
    .await?;
    http.put_plugin(
        &PluginId::from("ene.perception"),
        &ene_protocol::http::PutPluginRequest {
            enabled: false,
            settings: Default::default(),
            revision: 0,
        },
    )
    .await?;

    let raw_file = std::fs::read_to_string(&config_path)?;
    ensure!(
        !raw_file.contains("sk-super-secret"),
        "API key must never be written to config.json: {raw_file}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&raw_file)?;
    ensure!(parsed["host"]["timezone"] == json!("Asia/Tokyo"));
    ensure!(parsed["connections"]["cloud"]["label"] == json!("Cloud OpenAI"));
    ensure!(parsed["model_assignments"]["language"]["model_id"] == json!("gpt-5"));
    ensure!(parsed["plugins"]["ene.perception"]["enabled"] == json!(false));

    first.stop().await;

    // Boot #2: restart over the same directory and verify everything restores
    // from `config.json`.
    let second = HostServer::start(
        HostConfig::new(&state_dir)
            .with_secrets(secrets)
            .with_assets(support::assets()),
    )
    .await?;
    let http2 = ene_client_sdk::HostHttpClient::new(
        second.base_url.clone(),
        Some(second.local_token.clone()),
    );
    let restored = http2.host_settings().await?;
    ensure!(
        restored.timezone == "Asia/Tokyo" && restored.lan_direct_enabled && restored.revision == 1,
        "host settings restored from config.json: {restored:?}"
    );
    let connections = second.kernel.list_connections();
    ensure!(
        connections.len() == 1 && connections[0].id.as_str() == "cloud",
        "connection restored from config.json: {connections:?}"
    );
    let assignments = second.kernel.list_model_assignments();
    ensure!(
        assignments.len() == 1 && assignments[0].model_id == "gpt-5",
        "model assignment restored from config.json: {assignments:?}"
    );

    // Edit `config.json` externally while Boot #2 is running: the next HTTP
    // write must be refused with `409 changed_elsewhere` without clobbering the
    // manual edit on disk.
    let manual = "{\n  \"host\": {\n    \"timezone\": \"Europe/Berlin\",\n    \"lan_direct_enabled\": false\n  }\n}\n";
    std::fs::write(&config_path, manual)?;

    let response = reqwest::Client::new()
        .put(format!("{}v1/settings/host", second.base_url))
        .bearer_auth(&second.local_token)
        .json(&json!({
            "timezone": "UTC",
            "lan_direct_enabled": false,
            "revision": restored.revision,
        }))
        .send()
        .await?;
    refusal(response).await?.expect(
        409,
        ErrorReason::ChangedElsewhere,
        "external manual edit of config.json must refuse HTTP overwrite",
    )?;
    ensure!(
        std::fs::read_to_string(&config_path)? == manual,
        "manual edit on disk must remain intact"
    );

    second.stop().await;
    Ok(())
}
