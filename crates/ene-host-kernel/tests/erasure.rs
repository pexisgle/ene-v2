//! Erasing: what goes, what stays, and what the plugins are told. One test per
//! invariant, each driven through the real kernel.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{CompanionId, PluginId},
    types::ErrorReason,
};
use ene_host_kernel::{Kernel, PluginConfig};
use ene_plugin_abi::{
    descriptor::{DataClass, HookEvent},
    hooks::EraseScope,
    host::IndexQuery,
};
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore};
use serde_json::{Map, json};
use std::sync::Arc;
use support::*;

/// A kernel over a store on disk, so a plugin's own files can be watched.
async fn on_disk(folder: &tempfile::TempDir) -> (CoreStore, Kernel) {
    let store = CoreStore::open(folder.path()).await.expect("store");
    let settings = SettingsStore::open_file(folder.path().join("config.json")).expect("settings");
    let kernel = Kernel::new(
        store.clone(),
        settings.clone(),
        SecretStore::memory(),
        registry_with(&store, &settings).await,
        None,
    )
    .await
    .expect("kernel");
    (store, kernel)
}

/// One plugin's KV value.
async fn kept(store: &CoreStore, plugin: &str, key: &str) -> bool {
    store
        .kv_get(&PluginId::from(plugin), key)
        .await
        .expect("kv")
        .is_some()
}

#[tokio::test]
async fn erasing_the_history_keeps_the_settings_and_the_usage() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    harness.exchange("これは覚えておいて").await;
    let usage = harness.kernel.query_usage(None, None).await.expect("usage");
    assert!(!usage.is_empty(), "usage should be recorded before erasure");

    harness
        .kernel
        .erase_history(Some(&CompanionId::from(COMPANION)))
        .await
        .expect("the history is erased");

    assert!(harness.texts().await.is_empty(), "the conversation is gone");
    let (companions, connections, assignments) = (
        harness.kernel.list_companions().await.expect("companions"),
        harness.kernel.list_connections(),
        harness.kernel.list_model_assignments(),
    );
    assert_eq!(
        (companions.len(), connections.len(), assignments.len()),
        (1, 1, 1),
        "the companion and its settings are kept"
    );
    assert_eq!(
        harness
            .kernel
            .query_usage(None, None)
            .await
            .expect("usage")
            .len(),
        usage.len(),
        "usage never contains what was said, so it is kept"
    );
}

#[tokio::test]
async fn an_erase_stops_the_running_turn_before_it_writes_anything() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["消える前の返事"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    let held = harness.turn_id().await;
    gates.wait_started().await;

    harness.kernel.erase_history(None).await.expect("erased");
    let ended = harness.turn_events().await;

    assert_eq!(
        phase(&ended),
        ene_protocol::control::TurnPhase::Stopped,
        "a reply computed before an erase is closed, not kept"
    );
    assert!(messages(&ended).is_empty(), "nothing is written back");
    assert!(
        harness.texts().await.is_empty(),
        "the erased history stays empty"
    );
    let error = harness
        .kernel
        .stop_turn(&held)
        .await
        .expect_err("the erased turn is over");
    assert_eq!(error.reason, ErrorReason::NotFound);
}

#[tokio::test]
async fn an_erase_discards_the_compaction_that_was_running() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness.small_context().await;
    provider.hold(Held::Summary, &gates);
    // Twelve exchanges give twenty-four messages, past the soft threshold.
    for index in 0..12 {
        harness.exchange(&format!("message {index}")).await;
    }
    gates.wait_started().await;

    harness
        .kernel
        .erase_history(Some(&CompanionId::from(COMPANION)))
        .await
        .expect("the history is erased");
    gates.proceed().await;
    harness.exchange("はじめまして").await;

    assert!(
        harness.summary().await.is_none(),
        "a summary computed before the erase is never committed"
    );
    assert_eq!(harness.texts().await, ["はじめまして", "うん。"]);
}

#[tokio::test]
async fn an_erase_forgets_the_prefix_a_failing_hook_would_be_given_back() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::BeforeTurn])
            .answering(
                Answers::default()
                    .contribution(ene_plugin_abi::hooks::PromptContribution {
                        static_prefix: Some("覚えていること: 川を歩いた".to_owned()),
                        dynamic_tail: None,
                    })
                    .failing(vec![false, true]),
            ),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;
    let prefix_sent = || {
        let sent = provider.requests().pop().expect("the answer was asked for");
        message_text(&sent.messages[0]).contains("川を歩いた")
    };

    harness.exchange("やあ").await;
    assert!(prefix_sent(), "the plugin's prefix is in the prompt");
    harness.kernel.erase_history(None).await.expect("erased");
    harness.exchange("はじめまして").await;

    assert!(
        !prefix_sent(),
        "a prefix that describes an erased history is not handed back"
    );
}

#[tokio::test]
async fn an_erase_forgets_the_cursor_a_plugin_left() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    for index in 0..30 {
        history.push(said(&harness.store, &format!("古い話 {index}")).await);
    }
    overflow(&mut harness, &provider).await;
    until("the plugin is handed its range", || async {
        (!memory.compacts().is_empty()).then_some(())
    })
    .await;
    let cursor_rows = harness
        .store
        .list_records::<serde_json::Value>("compact_cursor")
        .await
        .expect("the cursors are readable");
    assert!(!cursor_rows.is_empty(), "the plugin left a cursor behind");

    harness.kernel.erase_history(None).await.expect("erased");

    assert!(
        harness
            .store
            .list_records::<serde_json::Value>("compact_cursor")
            .await
            .expect("the cursors are readable")
            .is_empty(),
        "a cursor into an erased history is gone with it"
    );
}

#[tokio::test]
async fn an_erase_takes_a_plugins_conversation_files_and_rows_but_keeps_its_settings() {
    let folder = tempfile::tempdir().expect("a folder");
    let (store, kernel) = on_disk(&folder).await;
    let skills = Arc::new(FakePlugin::hook("a.skills"));
    kernel
        .register_plugin(handle(&skills), true)
        .await
        .expect("registered");
    let data = store.plugin_data_dir(&skills.id()).expect("a data folder");
    let learned = data.join("skills").join("learned.md");
    let person_wrote = data.join("settings").join("skills").join("user.md");
    for (path, text) in [
        (&learned, "# learned on the way"),
        (&person_wrote, "# how the person builds"),
    ] {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("made");
        std::fs::write(path, text).expect("written");
    }
    let host = skills.host();
    let companion = CompanionId::from(COMPANION);
    for (id, class) in [
        ("talk", DataClass::Conversation),
        ("pref", DataClass::Settings),
    ] {
        let mut document = document(id, class, "会議は10時から");
        document.companion_id = Some(companion.clone());
        host.index_put(document).await.expect("indexed");
    }
    // The erase still has to reach files of a plugin that is off this run.
    kernel
        .configure_plugin(
            &skills.id(),
            PluginConfig {
                settings: Map::new(),
                enabled: false,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("turned off");

    kernel.erase_history(None).await.expect("erased");

    assert!(
        !learned.exists() && !data.join("skills").exists(),
        "a skill the companion learned is conversation data"
    );
    assert!(
        person_wrote.exists(),
        "the person's own skill stays: `settings/` is not conversation data"
    );
    // The context the plugin held while it ran is gone with it, so the rows are
    // read back through the instance the person just turned on again.
    kernel
        .configure_plugin(
            &skills.id(),
            PluginConfig {
                settings: Map::new(),
                enabled: true,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("turned back on");
    let rows = skills
        .host()
        .index_search(IndexQuery {
            text: Some("会議".to_owned()),
            limit: 5,
            ..IndexQuery::default()
        })
        .await
        .expect("the index answers");
    assert!(
        rows.iter().all(|hit| hit.id != "talk"),
        "a conversation-class row is erased with the history: {rows:?}"
    );
    assert!(
        rows.iter().any(|hit| hit.id == "pref"),
        "a setting-class row is kept: {rows:?}"
    );
}

/// Two plugins that keep a value each, and are told about erasures.
async fn two_keepers() -> (Harness, Arc<FakePlugin>, Arc<FakePlugin>) {
    let first = Arc::new(
        FakePlugin::hook("plugin.a")
            .hearing(&[HookEvent::OnHistoryErased, HookEvent::OnCompanionDeleted]),
    );
    let second = Arc::new(
        FakePlugin::hook("plugin.b")
            .hearing(&[HookEvent::OnHistoryErased, HookEvent::OnCompanionDeleted]),
    );
    let harness = Harness::start_with(vec![first.clone(), second.clone()]).await;
    for plugin in [&first, &second] {
        plugin
            .host()
            .storage_set(
                "profile",
                json!({ "name": "kept" }),
                DataClass::Conversation,
            )
            .await
            .expect("the plugin keeps something");
        plugin
            .host()
            .index_put(document(
                "episode",
                DataClass::Conversation,
                "会議は10時から",
            ))
            .await
            .expect("indexed");
    }
    (harness, first, second)
}

#[tokio::test]
async fn erasing_one_plugins_data_is_told_once_and_never_touches_another() {
    let (harness, first, second) = two_keepers().await;

    harness
        .kernel
        .erase_plugin_data(&first.id(), None)
        .await
        .expect("the plugin's data is erased");

    let told = first.erasures();
    assert_eq!(told.len(), 1, "the plugin is told once");
    assert_eq!(told[0].scope, EraseScope::All);
    assert_eq!(told[0].companion_id, None);
    assert!(
        second.erasures().is_empty(),
        "resetting one plugin's data is not a reason to disturb the rest"
    );
    assert_eq!(
        first.host().storage_get("profile").await.expect("read"),
        None,
        "everything the plugin kept is gone"
    );
    assert_eq!(
        second.host().storage_get("profile").await.expect("read"),
        Some(json!({ "name": "kept" })),
        "the other plugin keeps its own data"
    );
    for (case, plugin) in [("erased", &first), ("kept", &second)] {
        let answered = plugin
            .host()
            .index_get("episode")
            .await
            .expect("read")
            .is_some();
        assert_eq!(
            answered,
            case == "kept",
            "`{case}`: DELETE /v1/plugins/{{id}}/data promises both halves"
        );
    }
}

#[tokio::test]
async fn erasing_one_companions_part_keeps_the_plugins_other_data() {
    let (harness, first, second) = two_keepers().await;
    let companion = CompanionId::from(COMPANION);

    harness
        .kernel
        .erase_plugin_data(&first.id(), Some(&companion))
        .await
        .expect("the companion's data is announced");

    let told = first.erasures();
    assert_eq!(
        told.len(),
        1,
        "only the companion's part is announced, once"
    );
    assert_eq!(told[0].scope, EraseScope::Conversation);
    assert_eq!(told[0].companion_id.as_ref(), Some(&companion));
    assert!(second.erasures().is_empty(), "only that plugin is told");
    assert_eq!(
        first.host().storage_get("profile").await.expect("read"),
        Some(json!({ "name": "kept" })),
        "the core cannot tell whose rows these are, so it leaves them"
    );
}

#[tokio::test]
async fn a_stopped_plugins_data_can_be_erased_and_an_unknown_one_is_refused() {
    let folder = tempfile::tempdir().expect("a folder");
    let (store, kernel) = on_disk(&folder).await;
    let plugin = Arc::new(FakePlugin::hook("a.notes"));
    kernel
        .register_plugin(handle(&plugin), true)
        .await
        .expect("registered");
    plugin
        .host()
        .storage_set("k", json!(1), DataClass::Settings)
        .await
        .expect("stored");
    let data = store.plugin_data_dir(&plugin.id()).expect("a data folder");
    std::fs::create_dir_all(&data).expect("made");
    std::fs::write(data.join("index.sqlite"), b"notes").expect("written");
    kernel
        .configure_plugin(
            &plugin.id(),
            PluginConfig {
                settings: Map::new(),
                enabled: false,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("turned off");

    kernel
        .erase_plugin_data(&plugin.id(), None)
        .await
        .expect("erased");

    assert!(!data.exists(), "the data folder is gone");
    assert!(!kept(&store, "a.notes", "k").await, "and its rows with it");
    let missing = kernel
        .erase_plugin_data(&PluginId::from("nobody"), None)
        .await
        .expect_err("an unknown plugin");
    assert_eq!(missing.reason, ErrorReason::NotFound);
}

#[tokio::test]
async fn every_erase_moves_the_generation_on() {
    let notes = Arc::new(FakePlugin::hook("a.notes"));
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        notes.clone(),
    ])
    .await;
    let host = notes.host();
    let started = host.erase_generation().expect("the host pushes it");

    harness.kernel.erase_history(None).await.expect("erased");
    let erased = host.erase_generation().expect("the host pushes it");
    assert!(
        erased > started,
        "an erase of the history moves the generation on: {started} -> {erased}"
    );

    harness
        .kernel
        .put_companion(companion_named("mio"), 0)
        .await
        .expect("a second companion");
    harness
        .kernel
        .delete_companion(&CompanionId::from("mio"), true)
        .await
        .expect("the companion is deleted");
    assert!(
        host.erase_generation().expect("the host pushes it") > erased,
        "deleting a companion moves it too, so a stale write is discarded"
    );
}

#[tokio::test]
async fn a_stimulus_raised_while_erasing_fails_fast_instead_of_waiting() {
    // A plugin that raises a stimulus from `on_history_erased` would otherwise
    // wait for the loop the erase has paused, time its hook out, and turn the
    // erasure into a partial one.
    let scheduler = Arc::new(
        FakePlugin::hook("a.schedule")
            .hearing(&[HookEvent::OnHistoryErased])
            .with_stimulus_sources()
            .timeout(30_000)
            .emitting_on_erase(),
    );
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        scheduler.clone(),
    ])
    .await;

    let erased = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        harness.kernel.erase_history(None),
    )
    .await
    .expect("the erase never waits on the hook it is running");

    assert!(
        erased.is_ok(),
        "the erase is complete, not partial: {:?}",
        erased.err()
    );
    let results = scheduler.emit_results();
    assert_eq!(results.len(), 1, "the hook tried once: {results:?}");
    assert!(
        results[0].contains("being erased"),
        "the attempt is refused by name, so the plugin knows why: {results:?}"
    );
}

#[tokio::test]
async fn a_plugin_that_cannot_finish_leaves_a_partial_erase() {
    let broken = Arc::new(
        FakePlugin::hook("a.notes")
            .hearing(&[HookEvent::OnHistoryErased])
            .answering(Answers::default().all_failing()),
    );
    let harness =
        Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake")), broken]).await;

    let refused = harness
        .kernel
        .erase_history(None)
        .await
        .expect_err("a plugin that could not be told leaves the erase partial");

    assert_eq!(refused.reason, ErrorReason::PartialEraseFailed);
    assert!(refused.message.contains("a.notes"), "{refused}");
    assert!(
        harness.texts().await.is_empty(),
        "what could be erased is erased, and the failure names the rest"
    );
}

/// Fails one turn with a context overflow, which folds the history now instead
/// of waiting for the soft thresholds.
async fn overflow(harness: &mut Harness, provider: &FakePlugin) {
    provider.push_script(vec![Step::FailWith(
        ene_plugin_abi::model::ProviderErrorKind::ContextOverflow,
    )]);
    harness.exchange("やあ").await;
}
