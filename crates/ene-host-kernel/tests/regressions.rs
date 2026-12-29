//! Faults this kernel once had, each kept from coming back.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use ene_domain::{
    id::{BlobId, ClientId, CompanionId, MessageId, PluginId},
    safety::{Answerer, Attachment, InteractionRequest, Stimulus, StimulusKind, StimulusPatch},
    settings::{SettingField, SettingType},
    types::{EmbeddingPurpose, ErrorReason, ModelPriority, Risk, SpeakerKind, Urgency},
};
use ene_host_kernel::{Kernel, PluginConfig, models::StoredConnection, plugins::PluginHealth};
use ene_plugin_abi::{
    descriptor::{DataClass, HookEvent},
    hooks::{OnStimulusOutput, PromptContribution},
    host::{IndexDocument, IndexQuery},
    model::{
        AssistantMessage, ChatImage, EmbeddingRequest, Message, ProviderErrorKind, UserContent,
    },
};
use ene_protocol::control::{ServerControlMessage, TurnPhase, TurnStatePayload};
use ene_protocol::http::PutHostSettingsRequest;
use ene_store::{
    CoreStore,
    credentials::SecretStore,
    timeline::{NewMessage, StoredMessage, SummaryUpdate},
    turns::TurnStepKind,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use support::{
    CLIENT, COMPANION, FakePlugin, Gates, Harness, PluginRegistryExt as _, Step, assignment,
    connection, delta_text, ending, field, head_tool, message_role, message_text, messages,
    settings, typed,
};

const LATER: &str = "2026-01-02T00:00:00Z";

/// The configuration a settings screen sends for one plugin.
fn config(values: Value, enabled: bool) -> PluginConfig {
    PluginConfig {
        settings: settings(values),
        enabled,
        approved_tools: Vec::new(),
    }
}

/// A provider beside the plugins a test is about.
async fn harness_with(plugins: &[&Arc<FakePlugin>]) -> Harness {
    let mut all = vec![Arc::new(FakePlugin::provider("fake", "fake"))];
    all.extend(plugins.iter().map(|plugin| (*plugin).clone()));
    Harness::start_with(all).await
}

#[tokio::test]
async fn saving_a_connection_without_its_key_keeps_the_key() {
    let store = CoreStore::open_in_memory().await.expect("store");
    let secrets = SecretStore::memory();
    let slot = "connection.test.api_key";
    let with_slot = StoredConnection {
        secret_slot: Some(slot.to_owned()),
        ..connection()
    };
    let save = |connection: StoredConnection, secret: Option<&'static str>, revision: u64| {
        let (store, secrets) = (store.clone(), secrets.clone());
        async move {
            ene_host_kernel::models::put_connection(
                &store,
                &secrets,
                &connection,
                secret,
                revision,
            )
            .await
            .expect("saved");
            ene_host_kernel::models::list_connections(&store)
                .await
                .expect("listed")
                .remove(0)
        }
    };

    save(with_slot, Some("sk-1"), 0).await;
    let renamed = StoredConnection {
        label: "a new name".to_owned(),
        ..connection()
    };
    let saved = save(renamed.clone(), None, 1).await;
    assert_eq!(saved.label, "a new name");
    assert_eq!(saved.secret_slot.as_deref(), Some(slot));
    assert_eq!(secrets.get(slot).await.expect("the key"), "sk-1");

    let saved = save(renamed, Some(""), 2).await;
    assert_eq!(saved.secret_slot, None, "an empty key removes it");
    assert!(secrets.get(slot).await.is_err());
}

#[tokio::test]
async fn erasing_one_plugins_data_leaves_the_others_alone() {
    let events = [HookEvent::OnHistoryErased, HookEvent::OnCompanionDeleted];
    let target = Arc::new(FakePlugin::hook("a.notes").registering_on(&events, false, 100));
    let other = Arc::new(FakePlugin::hook("b.memory").registering_on(&events, false, 100));
    let harness = harness_with(&[&target, &other]).await;
    for plugin in [&target, &other] {
        plugin
            .host()
            .storage_set("k", json!(1), DataClass::Settings)
            .await
            .expect("stored");
    }

    harness
        .kernel
        .erase_plugin_data(&target.id(), None)
        .await
        .expect("erased");

    assert_eq!(target.hook_events(), vec![HookEvent::OnHistoryErased]);
    assert!(other.hook_events().is_empty(), "the other plugin kept all");
    let kept = |plugin: &Arc<FakePlugin>| {
        let host = plugin.host();
        async move { host.storage_get("k").await.expect("read") }
    };
    assert_eq!(kept(&target).await, None);
    assert_eq!(kept(&other).await, Some(json!(1)));
}

#[tokio::test]
async fn erasing_one_companions_part_keeps_the_rest_of_the_plugins_data() {
    let target = Arc::new(FakePlugin::hook("a.notes").registering_on(
        &[HookEvent::OnHistoryErased, HookEvent::OnCompanionDeleted],
        false,
        100,
    ));
    let harness = harness_with(&[&target]).await;
    target
        .host()
        .storage_set("k", json!(1), DataClass::Conversation)
        .await
        .expect("stored");
    let companion = CompanionId::from(COMPANION);

    harness
        .kernel
        .erase_plugin_data(&target.id(), Some(&companion))
        .await
        .expect("erased");
    assert_eq!(target.hook_events(), vec![HookEvent::OnHistoryErased]);
    let told = target.seen_erasures.lock().expect("erasures").clone();
    assert_eq!(
        told.len(),
        1,
        "only the companion's part is announced, once"
    );
    assert_eq!(
        told[0].companion_id.as_ref(),
        Some(&companion),
        "the announcement names the companion"
    );
    assert_eq!(
        target.host().storage_get("k").await.expect("read"),
        Some(json!(1)),
        "the core cannot tell whose rows these are, so it leaves them"
    );
}

#[tokio::test]
async fn a_stopped_plugins_data_can_be_erased() {
    let folder = tempfile::tempdir().expect("a folder");
    let store = CoreStore::open(folder.path()).await.expect("store");
    let registry = Arc::new(
        ene_host_kernel::plugins::PluginRegistry::load(store.clone())
            .await
            .expect("registry"),
    );
    let kernel = Kernel::new(store.clone(), SecretStore::memory(), registry)
        .await
        .expect("kernel");
    let plugin = Arc::new(FakePlugin::hook("a.notes"));
    kernel
        .register_plugin(plugin.clone(), true)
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
        .configure_plugin(&plugin.id(), config(json!({}), false))
        .await
        .expect("turned off");

    kernel
        .erase_plugin_data(&plugin.id(), None)
        .await
        .expect("erased");

    assert!(!data.exists(), "the data folder is gone");
    assert!(
        store
            .kv_get(&plugin.id(), "k")
            .await
            .expect("read")
            .is_none()
    );
    let missing = kernel
        .erase_plugin_data(&PluginId::from("nobody"), None)
        .await
        .expect_err("an unknown plugin");
    assert_eq!(missing.reason, ErrorReason::NotFound);
}

#[tokio::test]
async fn erasing_a_plugins_data_takes_its_index_rows_with_it() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider.clone()).await;
    let host = provider.host();
    for (id, class, text) in [
        ("talk", DataClass::Conversation, "会話の記録"),
        ("pref", DataClass::Settings, "設定の記録"),
    ] {
        host.index_put(IndexDocument {
            id: id.to_owned(),
            companion_id: Some(CompanionId::from(COMPANION)),
            data_class: class,
            text: text.to_owned(),
            metadata: json!({}),
            embedding: None,
            embedding_space_id: None,
        })
        .await
        .expect("indexed");
    }

    harness
        .kernel
        .erase_plugin_data(&provider.id(), None)
        .await
        .expect("the plugin's data is erased");

    for id in ["talk", "pref"] {
        assert!(
            host.index_get(id).await.expect("read").is_none(),
            "`{id}` is gone: DELETE /v1/plugins/{{id}}/data promises both halves"
        );
    }
}

#[tokio::test]
async fn a_backup_writes_a_copy_the_host_keeps_serving_through() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;

    let folder = tempfile::tempdir().expect("a folder");
    let dest = folder.path().join("backup.db");
    let written = harness
        .kernel
        .backup_database(&dest)
        .await
        .expect("the backup is written");
    assert!(written > 0, "the copy has bytes: {written}");
    assert_eq!(
        std::fs::metadata(&dest).expect("the file is there").len(),
        written
    );
    // The host kept serving: the history is still readable after the copy.
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 2);
}

#[tokio::test]
async fn a_plugin_that_starts_again_is_healthy_again() {
    let plugin =
        Arc::new(FakePlugin::hook("a.gate").registering_on(&[HookEvent::BeforeTool], true, 100));
    plugin.refuse_start.store(true, Ordering::SeqCst);
    let harness = harness_with(&[&plugin]).await;
    assert!(matches!(
        harness.plugins.health_of(&plugin.id()),
        PluginHealth::Tripped { .. }
    ));

    plugin.refuse_start.store(false, Ordering::SeqCst);
    harness
        .kernel
        .configure_plugin(&plugin.id(), config(json!({}), true))
        .await
        .expect("configured");
    assert_eq!(
        harness.plugins.health_of(&plugin.id()),
        PluginHealth::Healthy
    );
}

#[tokio::test]
async fn saving_what_the_settings_screen_shows_keeps_a_plugins_secret() {
    let declared: Vec<SettingField> = vec![
        field("token", SettingType::Secret, true),
        field("name", SettingType::Text, false),
    ];
    let plugin = Arc::new(FakePlugin::hook("a.search").with_settings(declared));
    let harness = harness_with(&[&plugin]).await;
    let plugin_id = plugin.id();
    let save = |values: Value| {
        harness
            .kernel
            .configure_plugin(&plugin_id, config(values, true))
    };
    let started = || Value::Object(plugin.started_with.lock().expect("settings").clone());

    save(json!({"token": "t-1", "name": "x"}))
        .await
        .expect("saved");
    save(json!({"token": null, "name": "y"}))
        .await
        .expect("saved again");
    assert_eq!(started(), json!({"token": "t-1", "name": "y"}));

    let refused = save(json!({"token": "", "name": "y"}))
        .await
        .expect_err("removing a required secret is refused");
    assert_eq!(refused.reason, ErrorReason::InvalidInput);
    assert_eq!(started(), json!({"token": "t-1", "name": "y"}));
}

#[tokio::test]
async fn an_embedding_slot_name_is_never_taken_for_a_model() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .put_model_assignments(vec![
            assignment("language", "test-model"),
            assignment("embedding", "embed-1"),
        ])
        .await
        .expect("assigned");
    provider
        .host()
        .model_embedding(EmbeddingRequest {
            model: "embedding".to_owned(),
            input: vec!["やあ".to_owned()],
            purpose: EmbeddingPurpose::Document,
            priority: ModelPriority::Background,
            local_only: false,
        })
        .await
        .expect("embedded");
    assert_eq!(
        *provider.embedding_models.lock().expect("models"),
        vec!["embed-1".to_owned()]
    );
}

/// Everything the test companion remembers, oldest first.
async fn timeline(harness: &Harness) -> Vec<StoredMessage> {
    harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 500)
        .await
        .expect("history")
        .messages
}

fn texts(messages: &[StoredMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

#[tokio::test]
async fn a_message_that_was_not_accepted_can_be_sent_again() {
    let mut harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    let (client, companion) = (ClientId::from(CLIENT), CompanionId::from(COMPANION));
    harness
        .kernel
        .dismiss_companion(&client, &companion)
        .await
        .expect("dismissed");
    let refused = harness
        .kernel
        .submit_stimulus(&client, typed("m-1", "いる？"), Vec::new())
        .await
        .expect_err("nobody is here");
    assert_eq!(refused.reason, ErrorReason::NotPresent);

    harness
        .kernel
        .call_companion(&client, &companion)
        .await
        .expect("called");
    harness
        .kernel
        .submit_stimulus(&client, typed("m-1", "いる？"), Vec::new())
        .await
        .expect("accepted");
    assert_eq!(ending(&harness.turn_events().await).0, TurnPhase::Completed);
    assert_eq!(texts(&timeline(&harness).await), ["いる？", "うん。"]);
}

#[tokio::test]
async fn a_message_sent_twice_at_once_is_saved_once() {
    let mut harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    let client = ClientId::from(CLIENT);
    let (first, second) = tokio::join!(
        harness
            .kernel
            .submit_stimulus(&client, typed("m-1", "やあ"), Vec::new()),
        harness
            .kernel
            .submit_stimulus(&client, typed("m-1", "やあ"), Vec::new()),
    );
    assert!(first.expect("accepted"), "the sentence was taken up");
    assert!(second.expect("accepted"), "a resend is accepted too");
    harness.turn_events().await;
    assert_eq!(texts(&timeline(&harness).await), ["やあ", "うん。"]);
}

#[tokio::test]
async fn a_resend_of_the_same_utterance_is_stored_once_across_a_restart() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let client = ClientId::from(CLIENT);
    assert!(
        harness
            .kernel
            .submit_stimulus(&client, typed("utterance-1", "やあ"), Vec::new())
            .await
            .expect("accepted")
    );
    harness.turn_events().await;

    harness.restart(vec![provider.clone()]).await;
    // A new run remembers nothing in memory, so only the store can recognize
    // the sentence the device sends again.
    assert!(
        harness
            .kernel
            .submit_stimulus(&client, typed("utterance-1", "やあ"), Vec::new())
            .await
            .expect("accepted"),
        "a resend is accepted without running again"
    );
    assert_eq!(
        texts(&timeline(&harness).await),
        ["やあ", "うん。"],
        "the sentence was stored once"
    );
    assert_eq!(provider.requests().len(), 1, "no second model call");
}

#[tokio::test]
async fn stopping_an_utterance_answers_404_when_the_store_never_saw_it() {
    let mut harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;

    let unknown = harness
        .kernel
        .stop_utterance(&ene_domain::id::UtteranceId::new_uuid())
        .await
        .expect_err("this host never saw that utterance");
    assert_eq!(unknown.reason, ErrorReason::NotFound);

    let said = harness.send("やあ").await;
    harness
        .kernel
        .stop_utterance(&ene_domain::id::UtteranceId::from(said))
        .await
        .expect("the stored utterance is known");
    harness.turn_events().await;
}

#[tokio::test]
async fn what_a_device_notices_is_never_the_persons_words() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let client = ClientId::from(CLIENT);
    harness
        .kernel
        .submit_stimulus(
            &client,
            Stimulus {
                kind: StimulusKind::PresenceObservation,
                urgency: Urgency::Queue,
                ..typed("seen-1", "うん、送って")
            },
            Vec::new(),
        )
        .await
        .expect("accepted");
    harness.turn_events().await;

    let kept = timeline(&harness).await;
    assert_eq!(texts(&kept), ["うん。"], "only the companion's own answer");
    assert!(
        kept.iter()
            .all(|message| message.speaker_kind != SpeakerKind::User),
        "nothing here may answer a confirmation for the person"
    );
    let read = message_text(
        provider
            .requests()
            .into_iter()
            .next()
            .expect("the turn was sent")
            .messages
            .last()
            .expect("input"),
    );
    assert!(read.contains("ユーザーの発言ではありません"), "{read}");
    assert!(read.contains("うん、送って"), "{read}");
}

#[tokio::test]
async fn the_persons_words_are_kept_as_typed_whatever_a_hook_does() {
    let hook = Arc::new(
        FakePlugin::hook("a.mask")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![
                OnStimulusOutput::Mutate {
                    patch: StimulusPatch {
                        text: Some("番号は***".to_owned()),
                        ..StimulusPatch::default()
                    },
                },
                OnStimulusOutput::Drop,
            ]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), hook]).await;

    harness.exchange("番号は123").await;
    let read = message_text(provider.requests()[0].messages.last().expect("input"));
    assert_eq!(read, "番号は***", "the model reads what the hook left");
    harness.send("ひとりごと").await;
    assert_eq!(
        texts(&timeline(&harness).await),
        ["番号は123", "うん。", "ひとりごと"]
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "a dropped message starts no turn"
    );
}

#[tokio::test]
async fn the_persons_name_in_the_history_is_not_their_devices_name() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .update_client(ene_host_kernel::ClientHello {
            label: "書斎の PC".to_owned(),
            ..support::hello()
        })
        .await
        .expect("renamed");
    harness.exchange("やあ").await;
    harness.exchange("それで？").await;
    let said = timeline(&harness).await;
    assert_eq!(
        said[0].speaker_name, "ユーザー",
        "the person is named as the person, not as the device they typed on"
    );
    let asked: Vec<String> = provider
        .requests()
        .into_iter()
        .flat_map(|request| request.messages)
        .map(|message| message_text(&message))
        .collect();
    assert!(
        !asked.iter().any(|text| text.contains("書斎の PC")),
        "the device's name never reaches the model: {asked:?}"
    );
}

#[tokio::test]
async fn a_failed_turn_names_its_reason_and_takes_the_message_back() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Fail("no answer")]));
    let mut harness = Harness::start(provider).await;
    let (phase, failure) = ending(&harness.exchange("やあ").await);
    let failure = failure.expect("why it failed");
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(failure.reason, ErrorReason::Unavailable);
    assert_eq!(failure.retracted_text.as_deref(), Some("やあ"));
    let log = harness
        .kernel
        .list_history(None, None, 10)
        .await
        .expect("the whole log");
    assert!(log.messages.is_empty(), "a taken-back message is nowhere");
}

#[tokio::test]
async fn a_rejected_key_fails_the_turn_as_a_provider_auth_failure() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::FailWith(ProviderErrorKind::Auth)]),
    );
    let mut harness = Harness::start(provider).await;
    let (phase, failure) = ending(&harness.exchange("やあ").await);
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(
        failure.expect("why it failed").reason,
        ErrorReason::ProviderAuth,
        "a rejected key is not an outage the person can retry"
    );
}

#[tokio::test]
async fn a_context_overflow_folds_the_history_even_below_the_soft_thresholds() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]),
    );
    let mut harness = Harness::start_with(vec![provider, memory.clone()]).await;
    // Enough to have something to fold, and far below the 24 messages or
    // 6 000 characters that start a compaction on their own.
    for index in 0..10 {
        said(&harness.store, &format!("古い話 {index}")).await;
    }

    let (phase, failure) = ending(&harness.exchange("やあ").await);
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(
        failure.expect("why it failed").reason,
        ErrorReason::ContextOverflow
    );

    // The summary is written behind the failed turn; let it settle.
    for _ in 0..100 {
        if !memory.seen_compacts.lock().expect("compacts").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let folded = memory.seen_compacts.lock().expect("compacts");
    assert_eq!(folded.len(), 1, "one compaction ran");
    assert!(
        folded[0].messages.len() >= 2,
        "the older messages were folded: {:?}",
        folded[0].messages.len()
    );
}

#[tokio::test]
async fn a_message_reaches_the_model_with_its_files_and_images() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let image = ChatImage {
        media_type: "image/png".to_owned(),
        data: vec![1, 2, 3],
    };
    let stimulus = Stimulus {
        attachments: vec![Attachment {
            name: "memo.txt".to_owned(),
            content: "牛乳".to_owned(),
        }],
        blob_ids: vec![BlobId::new_uuid()],
        ..typed("m-1", "これ見て")
    };
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), stimulus, vec![image.clone()])
        .await
        .expect("accepted");
    harness.turn_events().await;
    let requests = provider.requests();
    let read = requests[0].messages.last().expect("input");
    let images: Vec<&UserContent> = match read {
        Message::User { content } => content
            .iter()
            .filter(|part| matches!(part, UserContent::Image(_)))
            .collect(),
        _ => Vec::new(),
    };
    assert_eq!(
        images.len(),
        1,
        "the image travels with the input: {read:?}"
    );
    let block = serde_json::to_value(images[0]).expect("the image prints");
    assert_eq!(block["data"]["value"], json!([1, 2, 3]));
    assert_eq!(
        block["media_type"],
        json!("png"),
        "the media type the host declared survives"
    );
    let text = message_text(read);
    for part in ["これ見て", "memo.txt", "牛乳"] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(texts(&timeline(&harness).await), ["これ見て", "うん。"]);
}

/// A second companion on the same device.
async fn with_company(harness: &Harness) {
    let other = CompanionId::from("mio");
    harness
        .kernel
        .put_companion(
            ene_store::companions::NewCompanion {
                id: other.clone(),
                ..support::companion()
            },
            0,
        )
        .await
        .expect("created");
    harness
        .kernel
        .call_companion(&ClientId::from(CLIENT), &other)
        .await
        .expect("called");
}

#[tokio::test]
async fn a_message_someone_answered_is_not_taken_back() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Fail("no answer"), Step::Text(vec!["いるよ"])]),
    );
    let mut harness = Harness::start(provider).await;
    with_company(&harness).await;
    harness.send("だれかいる？").await;
    let mut events = harness.turn_events().await;
    events.extend(harness.turn_events().await);

    let retracted = events.iter().any(|frame| {
        matches!(&frame.message,
            ServerControlMessage::TurnState(TurnStatePayload { failure: Some(failure), .. })
            if failure.retracted_text.is_some())
    });
    assert!(!retracted, "the other companion answered it");
    assert_eq!(texts(&timeline(&harness).await), ["だれかいる？", "いるよ"]);
}

#[tokio::test]
async fn a_message_nobody_answered_is_taken_back_once() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Fail("no answer"), Step::Fail("no answer")]),
    );
    let mut harness = Harness::start(provider).await;
    with_company(&harness).await;
    harness.send("だれかいる？").await;
    let mut events = harness.turn_events().await;
    events.extend(harness.turn_events().await);
    let retracted = events
        .iter()
        .filter(|frame| {
            matches!(&frame.message,
                ServerControlMessage::TurnState(TurnStatePayload { failure: Some(failure), .. })
                if failure.retracted_text.is_some())
        })
        .count();
    assert_eq!(retracted, 1);
    assert_eq!(texts(&timeline(&harness).await), [""; 0]);
}

#[tokio::test]
async fn a_plugins_dynamic_tail_is_never_baked_into_the_recorded_turn() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::BeforeTurn], false, 100)
            .contributing(vec![PromptContribution {
                static_prefix: None,
                dynamic_tail: Some("いまは機嫌がいい".to_owned()),
            }]),
    );
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;
    harness.exchange("やあ").await;
    harness.exchange("それで？").await;

    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the recorded turns");
    assert!(
        turns
            .iter()
            .flat_map(|(_, steps)| steps.iter())
            .all(|step| !step.parts_json.contains("いまは機嫌がいい")),
        "a per-turn dynamic tail stays out of the stored steps, so the past turn is replayed unchanged"
    );
    let mut requests = provider.requests();
    let last = requests.pop().expect("the second turn was sent");
    assert_eq!(
        message_text(last.messages.last().expect("input")),
        "それで？",
        "the latest input is still last"
    );
    let first = requests.pop().expect("the first turn was sent");
    assert!(
        first
            .messages
            .iter()
            .any(|message| message_role(message) == "system"
                && message_text(message).contains("いまは機嫌がいい")),
        "the live turn reads it: {:?}",
        first.messages
    );
}

fn search() -> Step {
    Step::Tool {
        name: "session_search",
        arguments: json!({ "query": "なにか" }),
    }
}

#[tokio::test]
async fn a_turn_that_used_up_its_tool_rounds_still_answers() {
    let mut script = vec![search(); 8];
    script.push(Step::Text(vec!["見つからなかったよ"]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(script));
    let mut harness = Harness::start(provider.clone()).await;
    let events = harness.exchange("探して").await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert_eq!(delta_text(&events), "見つからなかったよ");
    assert_eq!(
        provider.requests().len(),
        9,
        "the round limit is still bounded"
    );
}

#[tokio::test]
async fn a_turn_that_never_answers_fails_instead_of_ending_in_silence() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![search(); 9]));
    let mut harness = Harness::start(provider.clone()).await;
    let (phase, failure) = ending(&harness.exchange("探して").await);
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(
        failure
            .and_then(|failure| failure.retracted_text)
            .as_deref(),
        Some("探して")
    );
    assert_eq!(provider.requests().len(), 9);
}

#[tokio::test]
async fn each_tool_round_repeats_only_its_own_words() {
    let say = |text| Step::SayAndTool {
        text,
        name: "session_search",
        arguments: json!({ "query": "なにか" }),
    };
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        say("見てみるね。"),
        say("もう少し。"),
        Step::Text(vec!["なかったよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    let events = harness.exchange("探して").await;
    let last = provider.requests().pop().expect("the last call");
    let said: Vec<String> = last
        .messages
        .iter()
        .filter(|message| message_role(message) == "assistant")
        .map(message_text)
        .collect();
    assert_eq!(said, ["見てみるね。", "もう少し。"]);
    assert_eq!(
        messages(&events)[0].text,
        "見てみるね。もう少し。なかったよ"
    );
}

#[tokio::test]
async fn every_message_is_folded_once_or_still_read_raw() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let companion = CompanionId::from(COMPANION);
    for index in 0..30 {
        harness.exchange(&format!("message {index}")).await;
        // The summary is written behind the reply; let it settle.
        if index >= 11 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    let folded: Vec<MessageId> = memory
        .seen_compacts
        .lock()
        .expect("compacts")
        .iter()
        .flat_map(|input| input.messages.iter().map(|message| message.id.clone()))
        .collect();
    let all: Vec<MessageId> = timeline(&harness)
        .await
        .into_iter()
        .map(|message| message.id)
        .collect();
    assert!(folded.len() >= 32, "two compactions ran: {}", folded.len());
    assert_eq!(folded, all[..folded.len()], "each message once, in order");
    let summary = harness
        .store
        .get_summary(&companion)
        .await
        .expect("read")
        .expect("a summary");
    assert_eq!(Some(&summary.up_to_message_id), folded.last());

    harness.exchange("最後").await;
    let request = provider
        .requests()
        .into_iter()
        .rfind(|request| {
            request
                .messages
                .last()
                .is_some_and(|message| message_text(message) == "最後")
        })
        .expect("the last dialogue call");
    assert!(
        request
            .messages
            .last()
            .is_some_and(|message| message_text(message) == "最後"),
        "the turn answers what the person just said"
    );
}

#[tokio::test]
async fn what_the_summary_covers_is_not_read_raw_again() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let companion = CompanionId::from(COMPANION);
    let mut ids = Vec::new();
    for index in 0..6 {
        ids.push(said(&harness.store, &format!("古い話 {index}")).await);
    }
    let seq = harness
        .store
        .message_seq(&ids[3])
        .await
        .expect("read")
        .expect("saved");
    harness
        .store
        .save_summary(&SummaryUpdate {
            companion_id: companion.clone(),
            up_to_message_id: ids[3].clone(),
            up_to_message_seq: seq,
            summary_text: "古い話をした".to_owned(),
            updated_at: LATER.to_owned(),
        })
        .await
        .expect("saved");

    harness.exchange("新しい話").await;
    let request = provider.requests().pop().expect("the dialogue call");
    let asked: Vec<String> = request
        .messages
        .iter()
        .filter(|message| message_role(message) != "system")
        .map(message_text)
        .collect();
    assert_eq!(
        asked.first().map(String::as_str),
        Some("[ユーザー]: 古い話 4"),
        "the history starts where the summary ends, with no gap"
    );
    assert!(
        !asked.iter().any(|text| text.contains("古い話 3")),
        "a message the summary covers is never read raw again: {asked:?}"
    );
    assert_eq!(
        asked
            .iter()
            .filter(|text| text.contains("新しい話"))
            .count(),
        1,
        "the person's own words are asked once: {asked:?}"
    );
}

#[tokio::test]
async fn a_failed_turn_costs_the_companion_no_summary() {
    let mut harness = Harness::start(Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Fail("no answer")]),
    ))
    .await;
    let companion = CompanionId::from(COMPANION);
    let old = said(&harness.store, "むかしの話").await;
    let seq = harness
        .store
        .message_seq(&old)
        .await
        .expect("read")
        .expect("saved");
    harness
        .store
        .save_summary(&SummaryUpdate {
            companion_id: companion.clone(),
            up_to_message_id: old,
            up_to_message_seq: seq,
            summary_text: "むかし話をした".to_owned(),
            updated_at: LATER.to_owned(),
        })
        .await
        .expect("saved");

    harness.exchange("これは失敗する").await;
    let summary = harness.store.get_summary(&companion).await.expect("read");
    assert!(summary.is_some(), "the summary said nothing about it");
}

#[tokio::test]
async fn a_client_that_subscribes_mid_reply_gets_the_text_so_far_and_the_rest() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_tools(vec![head_tool(
                "session_search",
                false,
                Risk::ReadOnly,
                false,
            )])
            .with_script(vec![
                Step::SayAndTool {
                    text: "途中まで",
                    name: "session_search",
                    arguments: json!({}),
                },
                Step::Text(vec!["のこり"]),
            ]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the reply started");
    gates.proceed().await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the model is asked again after the tool");

    let subscription = harness.kernel.subscribe();
    assert_eq!(subscription.active_turns.len(), 1, "the turn is running");
    let so_far = subscription.active_turns[0].buffered_text.clone();
    assert_eq!(so_far, "途中まで", "the snapshot carries what was said");

    let mut frames = subscription.frames;
    gates.proceed().await;
    let mut events = Vec::new();
    loop {
        let frame = frames.recv().await.expect("the kernel is up");
        let done = matches!(
            &frame.message,
            ServerControlMessage::TurnState(TurnStatePayload {
                phase: TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped,
                ..
            })
        );
        events.push(frame);
        if done {
            break;
        }
    }
    let reply = messages(&events).pop().expect("the reply was saved");
    assert_eq!(
        so_far + &delta_text(&events),
        reply.text,
        "the text in the snapshot plus the deltas after it is the whole reply"
    );
}

#[tokio::test]
async fn a_dismissed_companion_draws_nothing_while_its_reply_keeps_being_written() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_tools(vec![head_tool(
                "session_search",
                false,
                Risk::ReadOnly,
                false,
            )])
            .with_script(vec![
                Step::SayAndTool {
                    text: "ここまで",
                    name: "session_search",
                    arguments: json!({}),
                },
                Step::Text(vec!["のこり"]),
            ]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the reply started");
    gates.proceed().await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the model is asked again after the tool");

    // The person puts the companion to rest in the middle of its reply, so no
    // presence holds it any more.
    harness
        .kernel
        .dismiss_companion(&ClientId::from(CLIENT), &CompanionId::from(COMPANION))
        .await
        .expect("the holder may put it to rest");
    let drawn_before = harness.waiting();
    let running = harness.kernel.subscribe().active_turns;
    assert_eq!(
        running[0].buffered_text, "ここまで",
        "the first part is still held"
    );

    gates.proceed().await;
    let events = harness.turn_events().await;
    assert!(
        delta_text(&events).is_empty(),
        "a companion nobody holds draws nothing on every device: {:?}",
        drawn_before.iter().chain(events.iter()).collect::<Vec<_>>()
    );
    let reply = messages(&events).pop().expect("the reply was saved");
    assert_eq!(
        reply.text, "ここまでのこり",
        "the text is still buffered while no presence draws it"
    );
}

#[tokio::test]
async fn stopping_the_kernel_closes_a_running_turn_as_stopped() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["途中です"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the reply started");

    // The host stops while the turn is still inside the model call.
    let stopped = tokio::time::timeout(Duration::from_secs(10), harness.kernel.shutdown()).await;
    assert!(stopped.is_ok(), "the kernel stops in time");

    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the recorded turns");
    let (record, _steps) = turns.last().expect("the turn was recorded");
    assert_eq!(
        record.state, "stopped",
        "a turn the stop cut short is stopped, not failed"
    );
    assert!(
        record.failure_reason.is_none(),
        "{:?}",
        record.failure_reason
    );
    assert!(record.ended_at.is_some(), "its record was closed");
    assert_eq!(
        provider.shutdown_count.load(Ordering::SeqCst),
        1,
        "the plugin was stopped once"
    );
}

/// One message of the person, straight in the log.
async fn said(store: &CoreStore, text: &str) -> MessageId {
    let message = NewMessage {
        id: MessageId::new_uuid(),
        speaker_kind: SpeakerKind::User,
        companion_id: None,
        speaker_name: "ユーザー".to_owned(),
        turn_id: None,
        origin_utterance_id: None,
        origin_client_id: None,
        input: None,
        text: text.to_owned(),
        attachments_json: "[]".to_owned(),
        interrupted: false,
        internal_tool_json: None,
        created_at: LATER.to_owned(),
    };
    store
        .append_message(&message, &[CompanionId::from(COMPANION)])
        .await
        .expect("appended")
        .id
}

#[tokio::test]
async fn a_recorded_answer_is_replayed_with_its_origin_and_signature() {
    // The turn a provider returns, with the origin it names and the signature
    // its reasoning carries.
    let answer: AssistantMessage = serde_json::from_value(json!({
        "role": "assistant",
        "content": [
            {
                "type": "reasoning",
                "text": "まず落ち着こう",
                "native": {
                    "item": { "type": "reasoning", "signature": "sig-9" },
                    "fingerprint": "f-1",
                    "edited": false
                }
            },
            { "type": "text", "text": "おはよう！" }
        ],
        "origin": { "api": "openai.chat", "provider": "fake", "model": "test-model" }
    }))
    .expect("the fixture reads as an answer");
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Answer(answer.clone()), Step::Text(vec!["うん"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;
    harness.exchange("それで？").await;

    let second = provider.requests().pop().expect("the second turn was sent");
    let replayed = second
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant.clone()),
            _ => None,
        })
        .expect("the answer of the earlier turn is replayed");
    assert_eq!(
        replayed, answer,
        "the stored turn comes back exactly as the provider produced it, origin and signature included"
    );
    assert!(replayed.origin.is_some(), "the origin is kept");

    // The stored step holds the same answer, so a restart replays it too.
    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the recorded turns");
    let stored = turns
        .iter()
        .flat_map(|(_, steps)| steps.iter())
        .filter(|step| step.kind == TurnStepKind::Response)
        .find_map(|step| {
            serde_json::from_str::<AssistantMessage>(&step.parts_json)
                .ok()
                .filter(|assistant| !assistant.tool_calls().next().is_some())
        })
        .expect("the answer was recorded");
    assert_eq!(stored, answer, "the record keeps the provider's own turn");
}

#[tokio::test]
async fn the_host_settings_timezone_reaches_the_prompt() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider.clone()).await;

    let refused = harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Mars/Olympus".to_owned(),
            lan_direct_enabled: false,
            revision: 0,
        })
        .await
        .expect_err("an unknown timezone is refused");
    assert_eq!(refused.reason, ErrorReason::InvalidInput);
    assert_eq!(refused.field.as_deref(), Some("timezone"));

    let saved = harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: true,
            revision: 0,
        })
        .await
        .expect("Tokyo is an IANA timezone");
    assert_eq!(saved.timezone, "Asia/Tokyo");
    assert!(saved.lan_direct_enabled);
    assert_eq!(saved.revision, 1);

    let moved = harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Europe/Berlin".to_owned(),
            lan_direct_enabled: false,
            revision: 0,
        })
        .await
        .expect_err("the revision has moved since");
    assert_eq!(moved.reason, ErrorReason::ChangedElsewhere);

    harness.exchange("やあ").await;
    let sent = provider.requests().pop().expect("the turn was sent");
    let dynamic = sent
        .messages
        .iter()
        .find(|message| {
            message_role(message) == "system" && message_text(message).contains("現在の日時")
        })
        .expect("the dynamic tail carries the clock");
    let text = message_text(dynamic);
    assert!(
        text.contains("+09:00") && text.contains("Asia/Tokyo"),
        "the prompt shows the person's own clock: {text}"
    );
}

#[tokio::test]
async fn a_plugins_index_answers_short_japanese_and_is_erased_with_the_history() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;

    let host = provider.host();
    let companion = CompanionId::from(COMPANION);
    host.index_put(IndexDocument {
        id: "episode-1".to_owned(),
        companion_id: Some(companion.clone()),
        data_class: DataClass::Conversation,
        text: "明日の会議は10時から".to_owned(),
        metadata: json!({ "kind": "episode" }),
        embedding: Some(vec![1.0, 0.0]),
        embedding_space_id: Some("test-space".to_owned()),
    })
    .await
    .expect("the episode is indexed");
    host.index_put(IndexDocument {
        id: "setting-1".to_owned(),
        companion_id: None,
        data_class: DataClass::Settings,
        text: "会議の通知は静かにする".to_owned(),
        metadata: json!({ "kind": "preference" }),
        embedding: None,
        embedding_space_id: None,
    })
    .await
    .expect("the preference is indexed");

    for query in ["会", "会議"] {
        let hits = host
            .index_search(IndexQuery {
                text: Some(query.to_owned()),
                limit: 5,
                ..IndexQuery::default()
            })
            .await
            .expect("the index answers");
        assert!(
            hits.iter().any(|hit| hit.id == "episode-1"),
            "`{query}` finds the episode: {hits:?}"
        );
    }

    let hybrid = host
        .index_search(IndexQuery {
            text: Some("会議".to_owned()),
            embedding: Some(vec![0.9, 0.1]),
            embedding_space_id: Some("test-space".to_owned()),
            limit: 5,
            ..IndexQuery::default()
        })
        .await
        .expect("the hybrid search answers");
    assert_eq!(
        hybrid.first().map(|hit| hit.id.as_str()),
        Some("episode-1"),
        "both sides of the hybrid search rank the episode: {hybrid:?}"
    );

    let read = host
        .index_get("episode-1")
        .await
        .expect("the document is readable")
        .expect("the document is there");
    assert_eq!(read.metadata["kind"], json!("episode"));

    // The conversation goes with the history; a setting stays.
    harness
        .kernel
        .erase_history(Some(&companion))
        .await
        .expect("the history is erased");
    let episode = host
        .index_search(IndexQuery {
            text: Some("会議".to_owned()),
            limit: 5,
            ..IndexQuery::default()
        })
        .await
        .expect("the index answers");
    assert!(
        episode.iter().all(|hit| hit.id != "episode-1"),
        "a conversation-class document is erased with the history: {episode:?}"
    );
    assert!(
        episode.iter().any(|hit| hit.id == "setting-1"),
        "a setting-class document is kept: {episode:?}"
    );
}

#[tokio::test]
async fn a_companion_confirmation_is_escalated_to_the_person_once() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let harness = Harness::start(provider).await;
    let mut request = InteractionRequest {
        answerer: Answerer::Companion,
        ..support::user_interaction()
    };

    assert!(
        harness.kernel.escalate_interaction_to_user(&mut request),
        "the companion hands the doubtful call to the person"
    );
    assert_eq!(request.answerer, Answerer::User);
    assert!(
        !harness.kernel.escalate_interaction_to_user(&mut request),
        "an answer the person already owns is never escalated twice"
    );
}

#[tokio::test]
async fn the_recent_turns_of_a_conversation_are_what_a_hook_reads() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;

    let turns = harness
        .kernel
        .recent_conversation_turns(&CompanionId::from(COMPANION), 10)
        .await
        .expect("the recent turns are readable");
    assert_eq!(turns.len(), 2, "the person's words and the answer");
    assert_eq!(turns[0].speaker_kind, SpeakerKind::User);
    assert_eq!(turns[0].text, "やあ");
    assert_eq!(turns[1].speaker_kind, SpeakerKind::Companion);
    assert_eq!(turns[1].text, "はい");
    assert_eq!(turns[1].speaker_name, "エネ");
}

#[tokio::test]
async fn a_resource_page_without_an_enabled_plugin_answers_plugin_disabled() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider).await;
    let refused = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.list", json!({}))
        .await
        .expect_err("nothing provides memory.v1");
    assert_eq!(refused.reason, ErrorReason::PluginDisabled);
    assert!(refused.message.contains("memory.v1"), "{refused}");
}

#[tokio::test]
async fn a_resource_page_reaches_the_plugin_that_declares_it() {
    let mut sets = BTreeMap::new();
    sets.insert("memory.v1".to_owned(), vec!["memory.list".to_owned()]);
    let memory = Arc::new(FakePlugin::hook("ene.memory").with_action_sets(sets));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start_with(vec![provider, memory]).await;

    let answer = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.list", json!({ "limit": 10 }))
        .await
        .expect("the declaring plugin answers");
    assert_eq!(answer, json!({ "ok": true }));

    let missing = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.delete", json!({}))
        .await
        .expect_err("the plugin does not declare that action");
    assert_eq!(missing.reason, ErrorReason::PluginDisabled);

    harness
        .kernel
        .configure_plugin(&PluginId::from("ene.memory"), config(json!({}), false))
        .await
        .expect("the person turns it off");
    let off = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.list", json!({}))
        .await
        .expect_err("a plugin the person turned off answers nothing");
    assert_eq!(off.reason, ErrorReason::PluginDisabled);
}
