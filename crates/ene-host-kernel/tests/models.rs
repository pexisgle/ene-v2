//! The model side of the host: the connections and assignments the person
//! saves, what a stale screen or an orphaned assignment does, the reply ceiling,
//! a backup, and a call that may only run on this machine.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId},
    safety::StimulusKind,
    types::{EmbeddingPurpose, ErrorReason, ModelPriority, Urgency},
};
use ene_host_kernel::models::{
    StoredConnection, StoredModelAssignment, list_connections, put_connection,
};
use ene_plugin_abi::model::EmbeddingRequest;
use ene_store::{SettingsStore, credentials::SecretStore, records::RecordReplacement};
use serde_json::json;
use std::sync::Arc;
use support::*;

/// One saved connection, as the settings screen reads it back.
async fn saved(
    settings: &SettingsStore,
    secrets: &SecretStore,
    connection: StoredConnection,
    secret: Option<&'static str>,
    revision: u64,
) -> StoredConnection {
    put_connection(settings, secrets, &connection, secret, revision)
        .await
        .expect("saved");
    list_connections(settings).remove(0)
}

#[tokio::test]
async fn saving_a_connection_without_its_key_keeps_the_key() {
    let settings = SettingsStore::memory();
    let secrets = SecretStore::memory();
    let slot = "connection.test.api_key";
    let with_slot = StoredConnection {
        secret_slot: Some(slot.to_owned()),
        ..connection()
    };

    saved(&settings, &secrets, with_slot, Some("sk-1"), 0).await;
    let renamed = StoredConnection {
        label: "a new name".to_owned(),
        ..connection()
    };
    let kept = saved(&settings, &secrets, renamed.clone(), None, 1).await;
    assert_eq!(kept.label, "a new name");
    assert_eq!(
        kept.secret_slot.as_deref(),
        Some(slot),
        "the key slot is kept"
    );
    assert_eq!(secrets.get(slot).await.expect("the key"), "sk-1");

    let removed = saved(&settings, &secrets, renamed, Some(""), 2).await;
    assert_eq!(removed.secret_slot, None, "an empty key removes it");
    assert!(secrets.get(slot).await.is_err());
}

#[tokio::test]
async fn a_stale_assignment_revision_refuses_the_whole_save() {
    let harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    // `Harness::start` stored `language` at revision 1; a screen still showing
    // revision 0 must not overwrite it, and the other entry of the same request
    // must not land either.
    let refused = harness
        .kernel
        .put_model_assignments(vec![
            (assignment("language", "other-model"), 0),
            (assignment("embedding", "embed-1"), 0),
        ])
        .await
        .expect_err("a stale revision is refused");

    assert_eq!(refused.reason, ErrorReason::ChangedElsewhere);
    let kept = harness.kernel.list_model_assignments();
    assert_eq!(kept.len(), 1, "nothing was written: {kept:?}");
    assert_eq!(kept[0].model_id, "test-model");
}

#[tokio::test]
async fn a_host_wide_save_keeps_a_companion_override_it_cannot_name() {
    let harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    // An override another scope stored, under the id a host-wide save never
    // names.
    let override_assignment = StoredModelAssignment {
        companion_id: Some(CompanionId::from(COMPANION)),
        ..assignment("language", "companion-model")
    };
    harness
        .settings
        .replace_model_assignments(
            vec![RecordReplacement {
                id: override_assignment.key(),
                expected_revision: 0,
                value: ene_store::settings::ModelAssignmentData {
                    slot: Some(override_assignment.slot.clone()),
                    companion_id: override_assignment.companion_id.clone(),
                    connection_id: override_assignment.connection_id.clone(),
                    model_id: override_assignment.model_id.clone(),
                    settings: override_assignment.settings.clone(),
                },
            }],
            |_, _| false,
        )
        .await
        .expect("the override is stored");
    harness
        .save_assignments(vec![
            assignment("language", "test-model"),
            assignment("decision", "decider"),
        ])
        .await;
    // The host-wide save names only `language`: the override stays, and the host
    // slot it no longer names is deleted.
    harness
        .save_assignments(vec![assignment("language", "host-model")])
        .await;

    let kept = harness.kernel.list_model_assignments();
    assert!(
        kept.iter().any(
            |entry| entry.companion_id == Some(CompanionId::from(COMPANION))
                && entry.model_id == "companion-model"
        ),
        "the override survives: {kept:?}"
    );
    assert!(
        kept.iter()
            .any(|entry| entry.companion_id.is_none() && entry.model_id == "host-model"),
        "the host slot was saved: {kept:?}"
    );
    assert!(
        kept.iter().all(|entry| entry.slot != "decision"),
        "an unnamed host-wide slot is deleted: {kept:?}"
    );
}

#[tokio::test]
async fn an_embedding_slot_name_is_never_taken_for_a_model() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider.clone()).await;
    harness
        .save_assignments(vec![
            assignment("language", "test-model"),
            assignment("embedding", "embed-1"),
        ])
        .await;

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
        provider.embedding_models(),
        ["embed-1"],
        "a slot name the person typed is read as the slot, not as a model"
    );
}

#[tokio::test]
async fn a_backup_writes_a_copy_the_host_keeps_serving_through() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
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
    assert_eq!(
        harness.texts().await,
        ["やあ", "うん。"],
        "the host kept serving: the history is still readable after the copy"
    );
}

#[tokio::test]
async fn the_reply_ceiling_follows_the_assignments_context_length() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;

    harness.exchange("やあ").await;
    assert_eq!(
        provider.requests().pop().expect("the call").max_tokens,
        Some(4096),
        "no saved window gives the default ceiling"
    );

    let mut with_context = assignment("language", "test-model");
    with_context
        .settings
        .insert("context_length".to_owned(), json!(8192));
    harness.save_assignments(vec![with_context]).await;
    harness.exchange("またね").await;
    assert_eq!(
        provider.requests().pop().expect("the call").max_tokens,
        Some(2048),
        "a saved window gives a quarter of it"
    );
}

#[tokio::test]
async fn a_local_only_message_never_reaches_a_cloud_model() {
    let cloud = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["大丈夫"])]),
    );
    let local = Arc::new(
        FakePlugin::provider("local-plugin", "local")
            .with_script(vec![Step::Text(vec!["見えたよ"]), Step::Text(vec!["うん"])]),
    );
    let mut harness = Harness::start_with(vec![cloud.clone(), local.clone()]).await;
    harness
        .kernel
        .put_connection(local_connection(), None, 0)
        .await
        .expect("the local connection");
    harness
        .save_assignments(vec![assignment_on("here", "language", "local-model")])
        .await;
    let image = harness.blobs.put("image/png", vec![4, 4, 4]);
    let mut observation = typed("obs-1", "エディタに保存していない変更がある");
    observation.kind = StimulusKind::PresenceObservation;
    observation.urgency = Urgency::Queue;
    observation.local_only = true;
    observation.blob_ids = vec![image];

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), observation)
        .await
        .expect("the observation is accepted");
    harness.turn_events().await;

    // While the slot stays here, the machine's own model reads it.
    harness.exchange("見えた？").await;
    let here = request(&local, 1);
    assert!(
        asked(&here).contains("エディタに保存していない変更がある"),
        "{here:?}"
    );
    assert_eq!(
        images(&here).len(),
        1,
        "the local model reads the image too"
    );

    // The person moves the language slot to a cloud connection.
    harness
        .save_assignments(vec![assignment("language", "test-model")])
        .await;
    harness.exchange("どう？").await;
    let away = request(&cloud, 0);
    assert!(
        !asked(&away).contains("エディタに保存していない変更がある"),
        "the observation stays on the machine: {away:?}"
    );
    assert!(images(&away).is_empty(), "no image either: {away:?}");
    assert!(
        asked(&away).contains("見えたよ"),
        "what the companion said about it is still its own words: {away:?}"
    );
}

#[tokio::test]
async fn a_history_only_this_machine_may_read_never_falls_back_to_a_cloud_model() {
    let cloud = Arc::new(FakePlugin::provider("fake", "fake"));
    let local = Arc::new(FakePlugin::provider("local-plugin", "local"));
    let mut harness = Harness::start_with(vec![cloud.clone(), local.clone()]).await;
    harness
        .kernel
        .put_connection(local_connection(), None, 0)
        .await
        .expect("the local connection");
    // The companion's own model runs here and reads no image; the cloud model
    // everyone else uses would be next in line for one.
    let mut own = assignment_on("here", "language", "local-model");
    own.companion_id = Some(CompanionId::from(COMPANION));
    own.settings
        .insert("supports_images".to_owned(), json!(false));
    harness
        .save_assignments(vec![own, assignment("language", "test-model")])
        .await;
    let mut observation = typed("obs-1", "エディタに保存していない変更がある");
    observation.kind = StimulusKind::PresenceObservation;
    observation.urgency = Urgency::Queue;
    observation.local_only = true;
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), observation)
        .await
        .expect("the observation is accepted");
    harness.turn_events().await;
    assert_eq!(local.requests().len(), 1, "this machine's model read it");

    let mut picture = typed("say-1", "この画像はなに？");
    picture.blob_ids = vec![harness.blobs.put("image/png", vec![4, 4, 4])];
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), picture)
        .await
        .expect("the message is accepted");
    harness.turn_events().await;
    assert!(
        cloud.requests().is_empty(),
        "the observation in the history keeps the call here: {:?}",
        cloud.requests()
    );
}
