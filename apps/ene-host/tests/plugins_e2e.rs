//! The five built-in Host plugins through the real host: `ene.providers`,
//! `ene.memory`, `ene.approval`, `ene.perception` and `ene.host-tools`.
//!
//! Every test starts a bound `ene-host`, connects a real Control WS presence,
//! and speaks to a real OpenAI-compatible mock model over HTTP, so what is read
//! back is what the store, the kernel and the plugins actually did. Where a
//! route the specification names does not exist, the test uses the entrance the
//! host really has and says so: the person's own words arrive on
//! `POST /v1/chat/send` (the `/v1/stimuli` route refuses `user.text`), and an
//! observation carries no `app` metadata over the wire (the perception mask
//! matches a blocked app name in the text as well).

mod support;

use anyhow::{Context as _, ensure};
use ene_client_sdk::control::ControlSession;
use ene_domain::id::{CompanionId, UtteranceId};
use ene_domain::safety::StimulusKind;
use ene_domain::types::Urgency;
use ene_protocol::control::StimulusInput;
use ene_protocol::http::{ChatSendRequest, StimulusRequest};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use support::{
    COMPANION, LOCAL_CLIENT, RawHttp, Scripted, ScriptedModel, TestHost, WatchedTurn, await_turn,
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
async fn all_five_bundled_plugins_start_enabled() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let listed = RawHttp::new(&host).get_json("/v1/plugins").await?;
    let plugins = listed["plugins"].as_array().cloned().unwrap_or_default();
    for plugin_id in [
        "ene.providers",
        "ene.memory",
        "ene.approval",
        "ene.perception",
        "ene.host-tools",
    ] {
        let plugin = plugins
            .iter()
            .find(|plugin| plugin["plugin_id"] == plugin_id)
            .with_context(|| format!("{plugin_id} is part of the host: {listed}"))?;
        // The wire view carries no `bundled` flag: what a client can see is
        // that each of these starts on.
        ensure!(plugin["enabled"] == true, "{plugin_id} starts on: {plugin}");
    }
    Ok(())
}

#[tokio::test]
async fn memory_tool_call_persists_audits_and_recalls_in_next_turn() -> anyhow::Result<()> {
    let model = ScriptedModel::start(vec![
        Scripted::tool_call(
            "call-memory",
            "memory",
            json!({ "action": "remember", "text": REMEMBERED, "importance": 7 }),
        ),
        Scripted::Text("ミケだね、覚えたよ！".to_owned()),
        Scripted::Text("うん、覚えてるよ。".to_owned()),
    ])
    .await?;
    let host = TestHost::start()
        .await?
        .with_language_and_embedding_model(&model)
        .await?;
    let mut session = local_presence(&host).await?;
    let raw = RawHttp::new(&host);

    // Round 1: the head calls the pinned `memory` tool, and the answer the tool
    // gives is handed back to the model in round 2.
    let first = say(&host, &mut session, "うちの猫はミケだよ").await?;
    ensure!(
        first.deltas.contains("ミケだね、覚えたよ！"),
        "the second round streamed as the reply: {first:?}"
    );
    ensure!(
        model.embedding_calls() >= 1,
        "the memory the tool kept was embedded through the real provider"
    );

    let memories = raw.get_json("/v1/memories").await?;
    let kept = item_of(&memories, "items", REMEMBERED)?;
    ensure!(kept["companion_id"] == COMPANION, "{kept}");
    ensure!(kept["kind"] == "episodic", "the tool kept a memory: {kept}");
    ensure!(
        kept["importance"] == 7.0,
        "the importance travelled: {kept}"
    );
    let id = text_of(&kept, "id")?;
    let revision = kept["revision"]
        .as_u64()
        .with_context(|| format!("a memory carries its revision: {kept}"))?;

    // The person edits the memory; a second edit from the same read loses.
    let edited = raw
        .request_json(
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
    ensure!(edited["text"] == RECALLED, "{edited}");
    ensure!(
        edited["revision"] == revision + 1,
        "the memory moved on by one revision: {edited}"
    );
    let stale = raw
        .request_json(
            "PUT",
            &format!("/v1/memories/{id}"),
            &json!({ "text": "別の猫", "base_revision": revision }),
        )
        .await?;
    ensure!(
        stale.status() == reqwest::StatusCode::CONFLICT,
        "a stale edit is refused: {}",
        stale.status()
    );
    let stale: Value = stale.json().await?;
    ensure!(
        stale["error"]["reason"] == "changed_elsewhere",
        "the reason survives the route: {stale}"
    );

    // `ene.approval`'s `after_tool` hook audited the head's own tool call.
    let audit = raw.get_json("/v1/audit").await?;
    let entry = item_of(&audit, "entries", "memory")?;
    ensure!(entry["tool_name"] == "memory", "{entry}");
    ensure!(entry["decision"] == "allowed", "{entry}");

    // A second sentence brings the edited memory back into the prompt, though
    // nothing in the conversation ever said it.
    say(&host, &mut session, "ミケのこと覚えてる？").await?;
    let prompt = model.last_request()?.to_string();
    ensure!(
        prompt.contains(RECALLED),
        "the recalled memory rides in the prompt: {prompt}"
    );
    Ok(())
}

#[tokio::test]
async fn mind_skills_schedules_and_history_erase_respect_data_classes() -> anyhow::Result<()> {
    let model = ScriptedModel::start(vec![
        Scripted::tool_call(
            "call-memory",
            "memory",
            json!({ "action": "remember", "text": "星を見るのが好き", "importance": 6 }),
        ),
        Scripted::Text("覚えたよ。".to_owned()),
    ])
    .await?;
    let host = TestHost::start().await?.with_scripted_model(&model).await?;
    let mut session = local_presence(&host).await?;
    let raw = RawHttp::new(&host);

    // One turn that leaves a memory and an audit entry behind.
    say(&host, &mut session, "星を見るのが好きなんだ").await?;
    ensure!(
        raw.get_json("/v1/memories").await?["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "the head kept a memory"
    );

    exercise_mind(&raw).await?;
    exercise_skills(&host, &raw).await?;
    exercise_schedules(&raw).await?;
    ensure!(
        raw.get_json("/v1/audit").await?["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the audit log holds the tool call"
    );

    // Every companion's history goes: memory, mind, learned skills and the
    // conversation itself. Settings-like data stays.
    host.http.erase_history(None).await?;

    ensure!(
        raw.get_json("/v1/memories").await?["items"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "every memory is gone"
    );
    let mind = raw.get_json("/v1/mind/ene").await?;
    ensure!(mind["revision"] == 0, "the mind is reset: {mind}");
    ensure!(mind["emotion"] == "", "with no facet left: {mind}");
    ensure!(
        mind["relationship"] == "",
        "with no relationship left: {mind}"
    );
    let learned = raw.get("/v1/skills/learned-note").await?;
    ensure!(
        learned.status() == reqwest::StatusCode::NOT_FOUND,
        "a skill the companion learned is erased: {}",
        learned.status()
    );
    let learned: Value = learned.json().await?;
    ensure!(learned["error"]["reason"] == "not_found", "{learned}");
    ensure!(
        raw.get("/v1/skills/deploy").await?.status() == reqwest::StatusCode::OK,
        "a skill the person saved survives the erase"
    );
    ensure!(
        raw.get_json("/v1/schedules").await?["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["id"] == "morning")),
        "the schedules the person saved survive the erase"
    );
    ensure!(
        raw.get_json("/v1/audit").await?["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty()),
        "the audit log survives the erase"
    );
    Ok(())
}

#[tokio::test]
async fn perception_masks_secrets_and_blocks_configured_apps() -> anyhow::Result<()> {
    let model = ScriptedModel::start(vec![Scripted::Text("見ているよ。".to_owned())]).await?;
    let host = TestHost::start().await?.with_scripted_model(&model).await?;
    let mut session = local_presence(&host).await?;
    configure_perception(&host).await?;

    host.http
        .send_stimulus(&observed(&format!("terminal shows token {SECRET}")))
        .await?;
    let turn = await_turn(&mut session).await?;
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
async fn schedules_crud_and_disable_behavior() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let raw = RawHttp::new(&host);

    let saved = raw
        .request_json(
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
        saved.status() == reqwest::StatusCode::OK,
        "the schedule is saved: {}",
        saved.status()
    );
    let saved: Value = saved.json().await?;
    ensure!(saved["id"] == "standup", "{saved}");
    ensure!(saved["run_at"] == "0 9 * * 1-5", "{saved}");
    ensure!(saved["enabled"] == true, "a saved schedule runs: {saved}");
    ensure!(
        saved["companion_id"] == "ene",
        "the companion the route names binds the schedule: {saved}"
    );

    let listed = raw.get_json("/v1/schedules").await?;
    let entry = item_of(&listed, "entries", "standup")?;
    ensure!(entry["id"] == "standup", "{entry}");
    ensure!(entry["title"] == "朝会", "{entry}");
    ensure!(entry["companion_id"] == "ene", "{entry}");

    let removed = raw.delete("/v1/schedules/standup").await?;
    ensure!(
        removed.status() == reqwest::StatusCode::NO_CONTENT,
        "a delete answers 204: {}",
        removed.status()
    );
    ensure!(
        !raw.get_json("/v1/schedules").await?["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["id"] == "standup")),
        "the deleted schedule is gone"
    );

    // With `ene.host-tools` off, the page behind it says so instead of
    // pretending there are no schedules.
    support::disable_plugin(&host, "ene.host-tools").await?;
    let disabled = raw.get("/v1/schedules").await?;
    ensure!(
        disabled.status() == reqwest::StatusCode::CONFLICT,
        "a page whose plugin is off answers 409: {}",
        disabled.status()
    );
    let disabled: Value = disabled.json().await?;
    ensure!(
        disabled["error"]["reason"] == "plugin_disabled",
        "the refusal says why: {disabled}"
    );
    Ok(())
}

/// The `Mind` page: a revision-0 start, one edit, and a stale edit losing.
async fn exercise_mind(raw: &RawHttp) -> anyhow::Result<()> {
    let before = raw.get_json("/v1/mind/ene").await?;
    ensure!(before["revision"] == 0, "a fresh mind is at 0: {before}");
    ensure!(before["emotion"] == "", "with no emotion yet: {before}");

    let updated = raw
        .request_json(
            "PUT",
            "/v1/mind/ene",
            &json!({ "emotion": "わくわく", "relationship": "仲良し", "base_revision": 0 }),
        )
        .await?;
    ensure!(
        updated.status() == reqwest::StatusCode::OK,
        "the mind is saved: {}",
        updated.status()
    );
    let updated: Value = updated.json().await?;
    ensure!(updated["revision"] == 1, "{updated}");
    ensure!(updated["emotion"] == "わくわく", "{updated}");
    ensure!(updated["relationship"] == "仲良し", "{updated}");

    let stale = raw
        .request_json(
            "PUT",
            "/v1/mind/ene",
            &json!({ "emotion": "しょんぼり", "base_revision": 0 }),
        )
        .await?;
    ensure!(
        stale.status() == reqwest::StatusCode::CONFLICT,
        "a stale mind edit is refused: {}",
        stale.status()
    );
    let stale: Value = stale.json().await?;
    ensure!(stale["error"]["reason"] == "changed_elsewhere", "{stale}");
    Ok(())
}

/// Both skill directories: the person's saved one and one the companion
/// learned while it worked.
async fn exercise_skills(host: &TestHost, raw: &RawHttp) -> anyhow::Result<()> {
    let saved = raw
        .request_json(
            "PUT",
            "/v1/skills/deploy",
            &json!({ "description": "配備の手順", "body": "# Deploy\n\nrun it" }),
        )
        .await?;
    ensure!(
        saved.status() == reqwest::StatusCode::OK,
        "the skill is saved: {}",
        saved.status()
    );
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

    let listed = raw.get_json("/v1/skills").await?;
    let names = listed["skills"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|skill| skill["name"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    ensure!(names.contains(&"deploy".to_owned()), "{listed}");
    ensure!(names.contains(&"learned-note".to_owned()), "{listed}");
    let note = item_of(&listed, "skills", "learned-note")?;
    ensure!(
        note["description"] == "覚えた手順",
        "the learned summary is read from its frontmatter: {note}"
    );

    let read = raw.get_json("/v1/skills/deploy").await?;
    ensure!(read["name"] == "deploy", "{read}");
    ensure!(read["body"] == "# Deploy\n\nrun it", "{read}");
    Ok(())
}

/// One schedule through the page behind `ene.host-tools`.
async fn exercise_schedules(raw: &RawHttp) -> anyhow::Result<()> {
    let saved = raw
        .request_json(
            "PUT",
            "/v1/schedules/morning",
            &json!({
                "title": "朝の挨拶",
                "run_at": "0 9 * * 1-5",
                "text": "おはよう",
            }),
        )
        .await?;
    ensure!(
        saved.status() == reqwest::StatusCode::OK,
        "the schedule is saved: {}",
        saved.status()
    );
    let listed = raw.get_json("/v1/schedules").await?;
    let entry = item_of(&listed, "entries", "morning")?;
    ensure!(entry["title"] == "朝の挨拶", "{entry}");
    ensure!(entry["text"] == "おはよう", "{entry}");
    Ok(())
}

/// Turns on `ene.perception` with a deterministic pipeline: no quiet hours, the
/// highest frequency, no triage call, and one blocked app.
async fn configure_perception(host: &TestHost) -> anyhow::Result<()> {
    support::put_plugin_settings(
        host,
        "ene.perception",
        BTreeMap::from([
            ("frequency".to_owned(), json!("high")),
            // `start == end` is what the plugin documents as "quiet hours
            // off", so the test does not depend on the hour it runs at.
            ("quiet_hours_start".to_owned(), json!(0)),
            ("quiet_hours_end".to_owned(), json!(0)),
            ("triage_enabled".to_owned(), json!(false)),
            ("blocked_apps".to_owned(), json!([{ "name": BLOCKED_APP }])),
        ]),
    )
    .await
}

/// A connected local presence with the companion called onto it.
async fn local_presence(host: &TestHost) -> anyhow::Result<ControlSession> {
    let mut session =
        ControlSession::connect(&host.control_config(LOCAL_CLIENT, &host.host.local_token)).await?;
    support::read_settings_frame(&mut session).await?;
    host.http
        .call_companion(&CompanionId::from(COMPANION))
        .await?;
    Ok(session)
}

/// Says one sentence as the person and waits for the turn it starts.
async fn say(
    host: &TestHost,
    session: &mut ControlSession,
    text: &str,
) -> anyhow::Result<WatchedTurn> {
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
            .iter()
            .any(|phase| matches!(phase, ene_protocol::control::TurnPhase::Completed)),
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
            target_companion_id: Some(CompanionId::from(COMPANION)),
            text: Some(text.to_owned()),
            watch_ids: Vec::new(),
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
        .ok_or_else(|| anyhow::anyhow!("no `{key}` entry mentions {needle}: {list}"))
}

/// One string field of an entry.
fn text_of(entry: &Value, field: &str) -> anyhow::Result<String> {
    entry[field]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("`{field}` is a string in {entry}"))
}
