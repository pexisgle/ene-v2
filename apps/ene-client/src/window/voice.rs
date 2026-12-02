//! Microphone capture, hold-to-talk and playback state owned by the pod.

use super::*;

/// Whether the microphone is armed to listen on its own.
pub(super) fn auto_mic(window: &Window) -> bool {
    window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.automatic.load(Ordering::Relaxed))
}

/// Whether the hold-to-talk pad is currently held down.
pub(super) fn holding_ptt(window: &Window) -> bool {
    window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.held.load(Ordering::Relaxed))
}

pub(crate) fn toggle_auto_mic(window: &mut Window, cx: &mut Context<Window>) {
    if auto_mic(window) {
        if let Some(capture) = &window.capture {
            capture.automatic.store(false, Ordering::Relaxed);
        }
        window.capture.take();
    } else if let Some(capture) = microphone(window) {
        capture.automatic.store(true, Ordering::Relaxed);
    }
    cx.notify();
}

pub(crate) fn cancel_ptt(window: &mut Window, cx: &mut Context<Window>) {
    if let Some(capture) = &window.capture {
        capture.cancel();
    }
    window.voice.gate_open = false;
    cx.notify();
}

pub(super) fn stop_or_cancel(window: &mut Window, cx: &mut Context<Window>) {
    if holding_ptt(window) {
        cancel_ptt(window, cx);
        return;
    }
    if !window.notice.is_empty() {
        window.notice.clear();
        cx.notify();
        return;
    }
    if window.conversation().running() || !window.playback.utterance.is_empty() {
        window.playback.clear();
        stop_response(window);
        cx.notify();
    }
}

pub(super) fn toggle_speaker(window: &mut Window) {
    window.local.speaker = !window.local.speaker;
    if !window.local.speaker {
        window.playback.clear();
    }
    window.submit(Action::Speaker(window.local.speaker));
    window.persist();
}

/// Opens the microphone on first use, reporting why it could not be opened.
pub(super) fn microphone(window: &mut Window) -> Option<&Capture> {
    if window.capture.is_none() {
        match Capture::open(window.playback.amplitude(), window.events.clone()) {
            Ok(capture) => {
                window.capture = Some(capture);
                window.voice.mic_error = None;
            }
            Err(error) => {
                window.notice = "マイクを開けません。".into();
                window.voice.mic_ready = false;
                let message = "マイクを開けません。".to_owned();
                window.voice.mic_error = Some(message.clone());
                let _closed = window.events.send(VoiceEvent::Failed(message));
                tracing::warn!(%error, "the microphone could not be opened");
            }
        }
    }
    window.capture.as_ref()
}

/// Arms or releases the hold-to-talk pad.
pub(super) fn holding(window: &mut Window, value: bool, cx: &mut Context<Window>) {
    if value && !window.connected {
        return;
    }
    if value {
        microphone(window);
    }
    if let Some(capture) = &window.capture {
        capture.held.store(value, Ordering::Relaxed);
    }
    cx.notify();
}

/// Ends the diagnostic recording, e.g. when the studio leaves the voice chapter.
pub(crate) fn stop_voice_test(window: &mut Window) {
    if !window.settings.voice.recording {
        return;
    }
    window.settings.voice.recording = false;
    if let Some(capture) = &window.capture {
        capture.diagnostic.store(false, Ordering::Relaxed);
        capture.held.store(false, Ordering::Relaxed);
    }
    window.playback.interrupt();
}

/// Asks the host to stop the running turn for the active companion.
pub(super) fn stop_response(window: &mut Window) {
    if !window.companion.is_empty() {
        window.submit(Action::Stop(w::StopRequest {
            mutation: mutation(0),
            id: window.companion.clone(),
            ..Default::default()
        }));
    }
}

/// Writes the onboarding speaker onto the companion's character.
///
/// The voice lives on the character, not the companion, so the style picked
/// during setup is saved as a character edit before any model is applied.
pub(super) fn apply_voice_speaker(window: &mut Window) {
    let Some(speaker) = window.onboarding.selected_speaker().map(str::to_owned) else {
        return;
    };
    let Some(character) = window
        .snapshot
        .companions
        .iter()
        .find(|companion| {
            companion.id == window.companion
                && companion
                    .models
                    .iter()
                    .any(|model| model.role == w::model_selection::Role::Synthesis)
        })
        .and_then(|companion| {
            window
                .snapshot
                .characters
                .iter()
                .find(|character| character.id == companion.character_id)
        })
        .cloned()
    else {
        return;
    };
    if character.voice == speaker {
        return;
    }
    let mut updated = character.clone();
    updated.voice = speaker;
    window.submit(Action::PutCharacter(w::CharacterChange {
        mutation: mutation(character.revision),
        character: Some(updated).into(),
        ..Default::default()
    }));
}
