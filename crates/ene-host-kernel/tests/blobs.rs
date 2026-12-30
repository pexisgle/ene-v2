//! The files and images a turn carries: what the model reads, what a recorded
//! step keeps, and how long the host holds the bytes.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId},
    safety::Attachment,
    types::Urgency,
};
use ene_plugin_abi::descriptor::HookEvent;
use ene_protocol::control::TurnPhase;
use ene_store::turns::TurnStepKind;
use std::sync::Arc;
use support::*;

/// One message with these files and blobs on it.
fn with_files(
    text: &str,
    attachments: Vec<Attachment>,
    blobs: Vec<ene_domain::id::BlobId>,
) -> ene_domain::safety::Stimulus {
    ene_domain::safety::Stimulus {
        attachments,
        blob_ids: blobs,
        ..typed("m-1", text)
    }
}

#[tokio::test]
async fn a_message_reaches_the_model_with_its_files_and_its_image() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let image = harness.blobs.put("image/png", vec![1, 2, 3]);
    let stimulus = with_files(
        "これ見て",
        vec![Attachment {
            name: "memo.txt".to_owned(),
            content: "牛乳".to_owned(),
        }],
        vec![image],
    );

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), stimulus)
        .await
        .expect("accepted");
    harness.turn_events().await;

    let sent = request(&provider, 0);
    let images = images(&sent);
    assert_eq!(images.len(), 1, "the image travels with the input");
    assert_eq!(images[0].0, vec![1, 2, 3], "the provider reads the bytes");
    assert_eq!(
        images[0].1.as_deref(),
        Some("png"),
        "the media type the host declared survives"
    );
    let read = message_text(sent.messages.last().expect("the input"));
    for part in ["これ見て", "memo.txt", "牛乳"] {
        assert!(read.contains(part), "{read}");
    }
    assert_eq!(harness.texts().await, ["これ見て", "うん。"]);
}

#[tokio::test]
async fn a_queued_message_keeps_no_bytes_and_is_delivered_with_its_image() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let image = harness.blobs.put("image/png", vec![7, 7, 7, 7]);
    let mut news = with_files("あとで見て", Vec::new(), vec![image.clone()]);
    news.kind = ene_domain::safety::StimulusKind::ScheduleDue;
    news.urgency = Urgency::Queue;

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("accepted");

    let rows = harness.inbox().await;
    assert_eq!(rows.len(), 1);
    let stored: ene_domain::safety::Stimulus =
        serde_json::from_str(&rows[0].payload_json).expect("the stimulus");
    assert_eq!(stored.blob_ids, vec![image]);
    assert!(
        !rows[0].payload_json.contains("7,7,7,7"),
        "the inbox row holds no bytes: {}",
        rows[0].payload_json
    );
    let frames = harness.turn_events().await;
    assert_eq!(phase(&frames), TurnPhase::Completed);
    assert_eq!(images(&request(&provider, 0))[0].0, vec![7, 7, 7, 7]);
}

#[tokio::test]
async fn a_recorded_turn_names_its_image_and_the_next_turn_reads_the_bytes_again() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    // A photo the size of a real one: as a JSON number array it would dwarf
    // everything else the turn records.
    let bytes: Vec<u8> = (0..100 * 1024).map(|index| (index % 251) as u8).collect();
    let image = harness.blobs.put("image/jpeg", bytes.clone());
    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            with_files("これ見て", Vec::new(), vec![image.clone()]),
        )
        .await
        .expect("accepted");
    harness.turn_events().await;

    let first = images(&request(&provider, 0));
    assert_eq!(first[0], (bytes.clone(), Some("jpeg".to_owned())));

    let turns = harness.turns().await;
    let input = turns[0]
        .1
        .iter()
        .find(|step| step.kind == TurnStepKind::Input)
        .expect("the input is step 0");
    assert!(
        input.parts_json.len() < 1024,
        "the recorded input stays small: {} bytes",
        input.parts_json.len()
    );
    assert!(
        input.parts_json.contains(image.as_str()),
        "it names the blob: {}",
        input.parts_json
    );
    assert!(
        !turns[0]
            .1
            .iter()
            .any(|step| step.parts_json.contains("1,2,3,4")),
        "no step holds the bytes"
    );

    harness.exchange("もう一回").await;
    let second = images(&request(&provider, 1));
    assert_eq!(
        second,
        vec![(bytes, Some("jpeg".to_owned()))],
        "a replayed reference is resolved again"
    );
}

#[tokio::test]
async fn an_image_that_is_gone_becomes_text_and_the_turn_goes_on() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let image = harness.blobs.put("image/png", vec![9, 9, 9]);
    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            with_files("これ見て", Vec::new(), vec![image.clone()]),
        )
        .await
        .expect("accepted");
    harness.turn_events().await;
    harness.blobs.forget(&image);

    let frames = harness.exchange("まだある？").await;

    assert_eq!(
        phase(&frames),
        TurnPhase::Completed,
        "a lost image does not cost the turn"
    );
    let sent = request(&provider, 1);
    let asked = serde_json::to_string(&sent.messages).expect("the request prints");
    assert!(
        asked.contains("（画像は期限切れのため、もう見られません）"),
        "the person's image is replaced by text: {asked}"
    );
    assert!(
        !asked.contains(image.as_str()),
        "no reference reaches the provider"
    );
    assert!(images(&sent).is_empty(), "no bytes either");
}

#[tokio::test]
async fn a_blob_is_kept_from_the_moment_its_turn_starts_until_the_erase() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    let image = harness.blobs.put("image/png", vec![5, 5, 5]);
    let companion = CompanionId::from(COMPANION);

    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            with_files("これ見て", Vec::new(), vec![image.clone()]),
        )
        .await
        .expect("accepted");
    gates.wait_started().await;
    assert_eq!(
        harness.blobs.kept(&companion),
        [image.clone()].into(),
        "a reply that takes longer than the image's own life still has it"
    );
    gates.proceed().await;
    harness.turn_events().await;
    assert_eq!(
        harness.blobs.kept(&companion),
        [image].into(),
        "an answered turn keeps its own image"
    );

    harness
        .kernel
        .erase_history(Some(&companion))
        .await
        .expect("erased");
    assert!(
        harness.blobs.kept(&companion).is_empty(),
        "an erased history keeps nothing"
    );
}

#[tokio::test]
async fn an_image_a_summary_covers_is_let_go() {
    let memory = Arc::new(FakePlugin::hook("ene.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, memory.clone()]).await;
    harness.small_context().await;
    let image = harness.blobs.put("image/png", vec![6, 6, 6]);
    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            with_files("これ見て", Vec::new(), vec![image.clone()]),
        )
        .await
        .expect("accepted");
    harness.turn_events().await;
    let companion = CompanionId::from(COMPANION);
    assert!(harness.blobs.kept(&companion).contains(&image));

    // Enough words behind it that the older half is folded away, this turn
    // included.
    for index in 0..30 {
        said(&harness.store, &format!("そのあとの話 {index}")).await;
    }
    harness.exchange("まだ話してる").await;

    until("the image of a covered turn is let go", || async {
        (!memory.compacts().is_empty() && !harness.blobs.kept(&companion).contains(&image))
            .then_some(())
    })
    .await;
}
