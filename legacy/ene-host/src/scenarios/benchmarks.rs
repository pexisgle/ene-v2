//! What a listener hears of a reply, measured against a real speech engine.

use crate::{
    testing::{Reply, Scripted, TestHost, connection_to, playing, provider},
    voice::{WIRE_RATE, wav::encode_wav},
};
use anyhow::{Context as _, Result};
use ene_rpc::{self as w, audio_output::Event, model_selection::Role};
use std::time::{Duration, Instant};

/// Six sentences, one of them a single clause of more than sixty characters with
/// no punctuation, which leaves nowhere natural to cut it.
const LONG_REPLY: &str = "おはようございます、今日もいい天気ですね。\
昨日の会議で決まったことをまとめておきました。\
まず最初にお伝えしておきたいのはこの計画にはまだ検討すべき課題がいくつも残っているという点でして来週までに整理する必要があります\
そのうえで来月の予定を一緒に確認していきましょう。\
必要な資料はすでに共有フォルダに置いてあります。\
何か気になることがあればいつでも声をかけてください。";

/// How long the dialogue model waits between two deltas of its answer.
const DELTA: Duration = Duration::from_millis(20);

/// How long the utterance may take before the benchmark gives up.
const LIMIT: Duration = Duration::from_secs(120);

/// One packet of speech, and when a client got it.
struct Packet {
    at: Instant,
    pcm: Vec<u8>,
}

/// What an utterance asked for at `asked` sounded like to a client that starts
/// playing with the first packet it can hear.
fn report(asked: Instant, packets: &[Packet]) -> Result<serde_json::Value> {
    let heard = packets
        .iter()
        .position(|packet| packet.pcm.iter().any(|byte| *byte != 0))
        .context("nothing to hear arrived")?;
    let first = packets[heard].at;
    let mut played = first;
    let mut gap = Duration::ZERO;
    for packet in &packets[heard..] {
        gap = gap.max(packet.at.saturating_duration_since(played));
        played = played.max(packet.at) + playing(packet.pcm.len());
    }
    let samples: Vec<i32> = packets
        .iter()
        .flat_map(|packet| packet.pcm.as_chunks::<2>().0)
        .map(|sample| i16::from_le_bytes(*sample).into())
        .collect();
    let step = samples.windows(2).map(|pair| pair[0].abs_diff(pair[1]));
    Ok(serde_json::json!({
        "first_audio_ms": first.duration_since(asked).as_millis(),
        "last_audio_ms": played.duration_since(asked).as_millis(),
        "packets": packets.len(),
        "longest_gap_ms": gap.as_millis(),
        // A packet that does not go on where the one before it ended clicks.
        "largest_step": step.max(),
    }))
}

/// Speaks a reply through the VOICEVOX Engine at `ENE_TEST_VOICEVOX_ENDPOINT`, and
/// prints when it could be heard, how long it paused, and how smoothly its packets
/// join. `ENE_BENCH_WAV` names a file to keep the speech in.
#[tokio::test]
#[ignore = "requires a running VOICEVOX Engine"]
async fn real_voicevox_reply_bench() -> Result<()> {
    let engine = std::env::var("ENE_TEST_VOICEVOX_ENDPOINT")?;
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say(LONG_REPLY).paced(DELTA)]);
    let host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let engine = connection_to("engine", provider("voicevox", &engine));
    host.speak_through(engine, "3").await?;
    let device = host.device(Vec::new()).await?;
    let (_serving, http, config) = host.served().await?;
    let mut events = w::VoiceServiceClient::new(http, config)
        .output(w::AudioSubscription {
            device_id: device.id.clone(),
            ..Default::default()
        })
        .await?;
    let asked = Instant::now();
    host.say("今日の予定を教えて").await?;
    let mut packets = Vec::new();
    tokio::time::timeout(LIMIT, async {
        loop {
            let output = events.message::<w::AudioOutput>().await?;
            let at = Instant::now();
            let output = output.context("the output closed")?.to_owned_message();
            match output.event {
                Some(Event::Audio(chunk)) => packets.push(Packet { at, pcm: chunk.pcm }),
                Some(Event::End(_)) => return Ok(()),
                // Stopping a companion that says nothing names no utterance.
                Some(Event::Stop(_)) if output.utterance_id.is_empty() => {}
                Some(Event::Stop(_)) | None => anyhow::bail!("the utterance was cut short"),
            }
        }
    })
    .await??;
    println!("{}", report(asked, &packets)?);
    if let Some(path) = std::env::var_os("ENE_BENCH_WAV") {
        let pcm: Vec<u8> = packets
            .iter()
            .flat_map(|packet| &packet.pcm)
            .copied()
            .collect();
        std::fs::write(path, encode_wav(WIRE_RATE, &pcm))?;
    }
    Ok(())
}
