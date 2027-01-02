//! One pass through the real host per bundled plugin: `ene.providers` (with
//! `ene.memory`), `ene.approval`'s audit, the memory and host-tools pages,
//! `ene.perception`, and the data classes an erase respects.
//!
//! Each test starts a bound `ene-host`, connects a real Control WS presence and
//! speaks to a real OpenAI-compatible model over HTTP, so what is read back is
//! what the store, the kernel and the plugins actually did.

mod support;

use anyhow::{Context as _, ensure};
use ene_client_sdk::control::ControlSession;
use ene_domain::id::{CompanionId, UtteranceId};
use ene_domain::safety::StimulusKind;
use ene_domain::types::{ErrorReason, Urgency};
use ene_protocol::control::StimulusInput;
use ene_protocol::http::{ChatSendRequest, HistoryEraseRequest, StimulusRequest};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use support::{
    COMPANION, LOCAL_CLIENT, Model, RawHttp, Scripted, TestHost, Turn, await_turn, companion,
    refusal, set_plugin,
};

/// The memory the scripted model asks `ene.memory` to keep.
const REMEMBERED: &str = "飼い猫の名前はミケ";
/// The same memory after the person edited it: only a recall can carry this
/// text into a later prompt, since the conversation never said it.
const RECALLED: &str = "飼い猫の名前はミケ。三毛猫で、もう十歳。";
/// The secret a screen observation carries.
const SECRET: &str = "sk-live-secret999888777";
/// The mark `ene.perception` leaves over a secret.
const MASKED: &str = "[REDACTED]";
/// The app the person blocked, as the settings screen names it.
const BLOCKED_APP: &str = "1Password";

#[tokio::test]
async fn a_memory_tool_call_is_audited_and_recalled_in_the_next_turn() -> anyhow::Result<()> {
    let model = Model::start(vec![
        Scripted::tool_call(
            "call-memory",
            "memory",
            json!({ "action": "remember", "text": REMEMBERED, "importance": 7 }),
        ),
        Scripted::text("ミケだね、覚えたよ！"),
        Scripted::text("うん、覚えてるよ。"),
    ])
    .await?;
    let host = TestHost::start()
        .await?
        .with_model_and_embedding(&model)
        .await?;
    let mut desk = local_presence(&host).await?;
    let raw = RawHttp::local(&host);

    // Round 1: the head calls the pinned `memory` tool, whose answer is handed
    // back to the model in round 2.
    let turn = say(&host, &mut desk, "うちの猫はミケだよ").await?;
    ensure!(
        turn.deltas.contains("ミケだね、覚えたよ！"),
        "the second round streamed as the reply: {turn:?}"
    );
    ensure!(
        model.embedding_calls() >= 1,
        "the memory the tool kept was embedded through the real provider"
    );

    // `?q=` with nothing after it is what a settings screen sends for the whole
    // page: it lists the memories instead of searching for nothing.
    let memories = raw.get_json("/v1/memories?q=").await?;
    let kept = item_of(&memories, "items", REMEMBERED)?;
    ensure!(
        kept["companion_id"] == COMPANION
            && kept["kind"] == "episodic"
            && kept["importance"] == 7.0,
        "the tool kept a memory of this companion with its importance: {kept}"
    );
    let id = kept["id"].as_str().context("a memory carries its id")?;
    let revision = kept["revision"]
        .as_u64()
        .context("a memory carries its revision")?;

    // The person edits the memory; a second edit from the same read loses.
    let edited = raw
        .send_json(
            "PUT",
            &format!("/v1/memories/{id}"),
            &json!({ "text": RECALLED, "base_revision": revision }),
        )
        .await?;
    ensure!(
        edited.status() == reqwest::StatusCode::OK,
        "the edit is accepted: {}",
        edited.status()
    );
    let edited: Value = edited.json().await?;
    ensure!(
        edited["text"] == RECALLED && edited["revision"] == revision + 1,
        "the memory moved on by one revision: {edited}"
    );
    refusal(
        raw.send_json(
            "PUT",
            &format!("/v1/memories/{id}"),
            &json!({ "text": "別の猫", "base_revision": revision }),
        )
        .await?,
    )
    .await?
    .expect(409, ErrorReason::ChangedElsewhere, "a stale edit")?;

    // `ene.approval`'s `after_tool` hook audited the head's own tool call.
    let audit = raw.get_json("/v1/audit").await?;
    ensure!(
        item_of(&audit, "entries", "memory")?["decision"] == "allowed",
        "the call is in the audit log: {audit}"
    );

    // A later sentence brings the edited memory back into the prompt, though
    // nothing in the conversation ever said it.
    say(&host, &mut desk, "ミケのこと覚えてる？").await?;
    let prompt = model.last_request()?.to_string();
    ensure!(
        prompt.contains(RECALLED),
        "the recalled memory rides in the prompt: {prompt}"
    );
    Ok(())
}

#[tokio::test]
async fn the_memory_page_saves_a_mind_and_a_skill() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);
    let mind = format!("/v1/mind/{COMPANION}");

    let fresh = raw.get_json(&mind).await?;
    ensure!(
        fresh["revision"] == 0 && fresh["emotion"] == "",
        "a fresh mind is empty: {fresh}"
    );
    let saved = raw
        .send_json_ok(
            "PUT",
            &mind,
            &json!({ "emotion": "わくわく", "relationship": "仲良し", "base_revision": 0 }),
        )
        .await?;
    ensure!(
        saved["revision"] == 1
            && saved["emotion"] == "わくわく"
            && saved["relationship"] == "仲良し",
        "the mind is saved at the next revision: {saved}"
    );
    refusal(
        raw.send_json(
            "PUT",
            &mind,
            &json!({ "emotion": "しょんぼり", "base_revision": 0 }),
        )
        .await?,
    )
    .await?
    .expect(409, ErrorReason::ChangedElsewhere, "a stale mind edit")?;

    raw.send_json_ok(
        "PUT",
        "/v1/skills/deploy",
        &json!({ "description": "配備の手順", "body": "# Deploy\n\nrun it" }),
    )
    .await?;
    let read = raw.get_json("/v1/skills/deploy").await?;
    ensure!(
        read["body"] == "# Deploy\n\nrun it" && read["description"] == "配備の手順",
        "the person's own document comes back as written: {read}"
    );
    ensure!(
        raw.get_json("/v1/skills").await?["skills"]
            .as_array()
            .is_some_and(|skills| skills.iter().any(|skill| skill["name"] == "deploy")),
        "the saved skill is listed"
    );
    Ok(())
}

#[tokio::test]
async fn the_host_tools_page_saves_and_lists_a_schedule() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);

    let saved = raw
        .send_json_ok(
            "PUT",
            "/v1/schedules/standup",
            &json!({
                "title": "朝会",
                "run_at": "0 9 * * 1-5",
                "text": "朝会の時間です",
                "companion_id": "ene",
            }),
        )
        .await?;
    ensure!(
        saved["enabled"] == true,
        "a schedule saved without saying is on: {saved}"
    );
    let entry = item_of(&raw.get_json("/v1/schedules").await?, "entries", "standup")?;
    ensure!(
        entry["title"] == "朝会"
            && entry["run_at"] == "0 9 * * 1-5"
            && entry["companion_id"] == "ene",
        "the saved schedule is listed as it was saved: {entry}"
    );

    raw.send_ok("DELETE", "/v1/schedules/standup").await?;
    ensure!(
        !raw.get_json("/v1/schedules").await?["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["id"] == "standup")),
        "the deleted schedule is gone"
    );
    Ok(())
}

#[tokio::test]
async fn perception_masks_a_secret_and_drops_a_blocked_app() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text("見ているよ。")]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let mut desk = local_presence(&host).await?;
    // A deterministic pipeline: no quiet hours, the highest frequency, no
    // triage call, and one blocked app.
    set_plugin(
        &host,
        "ene.perception",
        true,
        BTreeMap::from([
            ("frequency".to_owned(), json!("high")),
            ("quiet_hours_start".to_owned(), json!(0)),
            ("quiet_hours_end".to_owned(), json!(0)),
            ("triage_enabled".to_owned(), json!(false)),
            ("blocked_apps".to_owned(), json!([{ "name": BLOCKED_APP }])),
        ]),
    )
    .await?;

    host.http
        .send_stimulus(&observed(&format!("terminal shows token {SECRET}")))
        .await?;
    let turn = await_turn(&mut desk).await?;
    ensure!(
        turn.failure.is_none(),
        "the observation reached the companion: {turn:?}"
    );
    let prompt = model.last_request()?.to_string();
    ensure!(
        !prompt.contains(SECRET),
        "the secret never reaches the model: {prompt}"
    );
    ensure!(
        prompt.contains(MASKED),
        "the observation is redacted in place: {prompt}"
    );

    // A blocked app is dropped before any turn: the accepted stimulus starts
    // nothing, so the model is not called again.
    let calls = model.calls();
    host.http
        .send_stimulus(&observed(&format!("{BLOCKED_APP} の保管庫を開いた")))
        .await?;
    ensure!(
        model.calls() == calls,
        "a blocked app starts no turn: {} / {calls}",
        model.calls()
    );
    Ok(())
}

#[tokio::test]
async fn erasing_history_respects_data_classes() -> anyhow::Result<()> {
    let model = Model::start(vec![
        Scripted::tool_call(
            "call-memory",
            "memory",
            json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
        ),
        Scripted::text("覚えたよ。"),
    ])
    .await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let mut desk = local_presence(&host).await?;
    let raw = RawHttp::local(&host);

    // One turn that leaves a memory and an audit entry behind.
    say(&host, &mut desk, "星を見るのが好きなんだ").await?;
    ensure!(
        !raw.get_json("/v1/memories").await?["items"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "the head kept a memory"
    );
    // The person's own data, and one skill only the companion learned.
    raw.send_json(
        "PUT",
        &format!("/v1/mind/{COMPANION}"),
        &json!({ "emotion": "わくわく", "base_revision": 0 }),
    )
    .await?;
    raw.send_json("PUT", "/v1/skills/deploy", &json!({ "body": "# Deploy" }))
        .await?;
    raw.send_json(
        "PUT",
        "/v1/schedules/morning",
        &json!({ "title": "朝の挨拶", "run_at": "0 9 * * 1-5", "text": "おはよう" }),
    )
    .await?;
    let learned = host
        .state_dir()
        .join("plugins-data")
        .join("ene.memory")
        .join("skills")
        .join("learned-note");
    std::fs::create_dir_all(&learned)?;
    std::fs::write(
        learned.join("SKILL.md"),
        "---\ndescription: 覚えた手順\n---\n\n作業で覚えた手順\n",
    )?;

    // Every companion's conversation goes: memory, mind, learned skills and the
    // dialogue itself. What the person saved stays.
    host.http
        .erase_history(&HistoryEraseRequest::default())
        .await?;

    ensure!(
        raw.get_json("/v1/memories").await?["items"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "every memory is gone"
    );
    let mind = raw.get_json(&format!("/v1/mind/{COMPANION}")).await?;
    ensure!(
        mind["revision"] == 0 && mind["emotion"] == "" && mind["relationship"] == "",
        "the mind is reset: {mind}"
    );
    refusal(raw.send("GET", "/v1/skills/learned-note").await?)
        .await?
        .expect(404, ErrorReason::NotFound, "a skill the companion learned")?;
    ensure!(
        raw.send("GET", "/v1/skills/deploy").await?.status() == reqwest::StatusCode::OK,
        "a skill the person saved survives the erase"
    );
    ensure!(
        raw.get_json("/v1/schedules").await?["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["id"] == "morning")),
        "the schedules the person saved survive the erase"
    );
    ensure!(
        !raw.get_json("/v1/audit").await?["entries"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "the audit log survives the erase"
    );
    Ok(())
}

#[tokio::test]
async fn a_broken_external_plugin_does_not_block_boot_and_reports_its_reason() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let broken_dir = temp.path().join("plugins/ext.broken");
    std::fs::create_dir_all(&broken_dir)?;
    // Leave the directory with no executable so startup discovery records a
    // load failure instead of aborting `HostServer::start`.
    let config = ene_host::HostConfig::new(temp.path())
        .with_secrets(ene_store::credentials::SecretStore::memory());
    let host = ene_host::HostServer::start(config).await?;
    let client = reqwest::Client::new();
    let plugins: Value = client
        .get(host.base_url.join("/v1/plugins")?)
        .bearer_auth(&host.local_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let broken = item_of(&plugins, "plugins", "ext.broken")?;
    ensure!(
        broken["plugin_id"] == "ext.broken" && broken["enabled"] == false,
        "a broken external plugin is surfaced in /v1/plugins: {broken}"
    );
    let views = host.kernel.list_plugins();
    let broken_view = views
        .iter()
        .find(|view| view.descriptor.id.as_str() == "ext.broken")
        .context("ext.broken should be present in kernel plugin views")?;
    ensure!(
        !broken_view.loaded
            && matches!(
                &broken_view.health,
                ene_host_kernel::plugins::PluginHealth::Tripped { reason }
                    if reason.contains("no executable")
            ),
        "the exact load failure reason is recorded on PluginView: {broken_view:?}"
    );
    // Built-in plugins wired in process through `PluginHandle::local` are
    // loaded and healthy.
    let memory_view = views
        .iter()
        .find(|view| view.descriptor.id.as_str() == "ene.memory")
        .context("ene.memory should be present in kernel plugin views")?;
    ensure!(
        memory_view.loaded && memory_view.health == ene_host_kernel::plugins::PluginHealth::Healthy,
        "built-in local plugin is healthy: {memory_view:?}"
    );
    host.stop().await;
    Ok(())
}

#[tokio::test]
async fn an_external_plugin_executable_is_discovered_and_served_over_dedicated_ipc()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    // The host discovers external plugins under `<state>/plugins/<id>/`: one
    // executable in a folder named by the id the plugin must declare.
    let plugin_dir = temp.path().join("plugins").join("ext.prototype");
    std::fs::create_dir_all(&plugin_dir)?;
    let exe = prototype_plugin_exe()?;
    let file_name = exe
        .file_name()
        .context("the prototype binary has a file name")?;
    std::fs::copy(&exe, plugin_dir.join(file_name))?;

    let config = ene_host::HostConfig::new(temp.path())
        .with_secrets(ene_store::credentials::SecretStore::memory());
    let host = ene_host::HostServer::start(config).await?;

    // The spawned process declared the id its folder names, and the kernel
    // registered it healthy over the dedicated IPC channel.
    let views = host.kernel.list_plugins();
    let view = views
        .iter()
        .find(|view| view.descriptor.id.as_str() == "ext.prototype")
        .context("ext.prototype should be present in kernel plugin views")?;
    ensure!(
        view.loaded && view.health == ene_host_kernel::plugins::PluginHealth::Healthy,
        "the external plugin is loaded and healthy over dedicated IPC: {view:?}"
    );

    // An action crosses the CBOR IPC channel, and the plugin's host callbacks
    // land in the host's real store and answer back over the same channel.
    let client = reqwest::Client::new();
    let answer: Value = client
        .post(host.base_url.join("/v1/plugins/ext.prototype/action")?)
        .bearer_auth(&host.local_token)
        .json(&json!({ "action": "kv.cas", "params": { "key": "note", "value": "v" } }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        answer["result"]["applied"] == json!(true) && answer["result"]["stored"] == json!("v"),
        "the external plugin answered over IPC through the host's own store: {answer}"
    );
    host.stop().await;
    Ok(())
}

/// The `ene-prototype-plugin` executable cargo built for this workspace.
///
/// Integration tests of `ene-host` cannot name another package's binary with
/// `CARGO_BIN_EXE_`, so the path is derived from this test binary's own
/// location by walking up towards the target directory: depending on the
/// cargo layout the test binary sits in `<target>/<profile>/deps/` or in
/// `<target>/<profile>/build/<pkg>/<metadata>/`, and the profile directory
/// that holds every workspace binary is one of the ancestors either way.
fn prototype_plugin_exe() -> anyhow::Result<PathBuf> {
    let test_exe = std::env::current_exe().context("the test binary path")?;
    let name = if cfg!(windows) {
        "ene-prototype-plugin.exe"
    } else {
        "ene-prototype-plugin"
    };
    for ancestor in test_exe.ancestors().skip(1).take(8) {
        let candidate = ancestor.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    anyhow::bail!(
        "the ene-prototype-plugin binary was not built near the test binary {}",
        test_exe.display()
    )
}

#[tokio::test]
async fn a_builtin_plugin_disables_and_reenables_cleanly() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::local(&host);

    // Disable `ene.memory` over HTTP: its resource route must answer 409 plugin_disabled.
    set_plugin(&host, "ene.memory", false, BTreeMap::new()).await?;
    refusal(raw.send("GET", "/v1/memories?q=").await?)
        .await?
        .expect(409, ErrorReason::PluginDisabled, "disabled memory plugin")?;

    // Re-enable `ene.memory`: the in-process handle stays alive and re-initializes.
    set_plugin(&host, "ene.memory", true, BTreeMap::new()).await?;
    let memories = raw.get_json("/v1/memories?q=").await?;
    ensure!(
        memories["items"].is_array(),
        "re-enabled remoc plugin answers standard routes again: {memories}"
    );
    Ok(())
}

/// A connected local presence with the companion called onto it.
async fn local_presence(host: &TestHost) -> anyhow::Result<ControlSession> {
    let mut session =
        ControlSession::connect(&host.control(LOCAL_CLIENT, &host.host.local_token)).await?;
    support::settings_frame(&mut session).await?;
    host.http.call_companion(&companion()).await?;
    Ok(session)
}

/// Says one sentence as the person and waits for the turn it starts.
async fn say(host: &TestHost, session: &mut ControlSession, text: &str) -> anyhow::Result<Turn> {
    host.http
        .send_chat(&ChatSendRequest {
            utterance_id: UtteranceId::new_uuid(),
            companion_id: Some(CompanionId::from(COMPANION)),
            text: text.to_owned(),
            attachments: Vec::new(),
            blob_ids: Vec::new(),
        })
        .await?;
    let turn = await_turn(session).await?;
    ensure!(
        turn.failure.is_none(),
        "the turn for {text:?} failed: {turn:?}"
    );
    ensure!(
        turn.phases
            .contains(&ene_protocol::control::TurnPhase::Completed),
        "the turn for {text:?} completed: {turn:?}"
    );
    Ok(turn)
}

/// One screen observation as a presence sends it.
fn observed(text: &str) -> StimulusRequest {
    StimulusRequest {
        kind: StimulusKind::PresenceObservation,
        input: StimulusInput {
            urgency: Urgency::DropIfBusy,
            target_companion_id: Some(companion()),
            text: Some(text.to_owned()),
            blob_ids: Vec::new(),
            local_only: false,
            app: None,
        },
    }
}

/// The first entry of `list` that mentions `needle` anywhere.
fn item_of(list: &Value, key: &str, needle: &str) -> anyhow::Result<Value> {
    list[key]
        .as_array()
        .and_then(|items| items.iter().find(|item| item.to_string().contains(needle)))
        .cloned()
        .with_context(|| format!("no `{key}` entry mentions {needle}: {list}"))
}
