//! Microphone capture, hold-to-talk and playback state owned by the pod.

use super::*;
use std::sync::Arc;

/// Whether the microphone is armed to listen on its own.
pub(super) fn auto_mic(window: &Window) -> bool {
    window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.signals.automatic.load(Ordering::Relaxed))
}

/// Whether the hold-to-talk pad is currently held down.
pub(super) fn holding_ptt(window: &Window) -> bool {
    window
        .capture
        .as_ref()
        .is_some_and(|capture| capture.signals.held.load(Ordering::Relaxed))
}

pub(crate) fn toggle_auto_mic(window: &mut Window, cx: &mut Context<Window>) {
    if auto_mic(window) {
        window.capture.take();
    } else if let Some(capture) = microphone(window) {
        capture.signals.automatic.store(true, Ordering::Relaxed);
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
    if window.conversation().running() || window.playback.speaking() {
        window.playback.clear();
        stop_response(window);
        cx.notify();
    }
}

pub(super) fn toggle_speaker(window: &mut Window) {
    window.local.speaker = !window.local.speaker;
    window.playback.set_speaker(window.local.speaker);
    window.submit(Action::Speaker(window.local.speaker));
    window.persist();
}

/// Opens the microphone on first use, reporting why it could not be opened.
pub(super) fn microphone(window: &mut Window) -> Option<&Capture> {
    if window.capture.is_none() {
        let opened = Capture::open(
            window.playback.far_end(),
            window.playback.amplitude(),
            window.local.vad,
            Arc::clone(&window.early_commit),
            window.models.clone(),
            window.events.clone(),
        );
        match opened {
            Ok(capture) => window.capture = Some(capture),
            Err(error) => {
                window.notice = "マイクを開けません。".into();
                let message = "マイクを開けません。".to_owned();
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
        capture.signals.held.store(value, Ordering::Relaxed);
    }
    cx.notify();
}

/// Ends the diagnostic recording, e.g. when the studio leaves the voice chapter.
pub(crate) fn stop_voice_test(window: &mut Window) {
    if !window.settings.voice.recording {
        return;
    }
    window.settings.voice.recording = false;
    let restore_auto = window.settings.voice.stop_test();
    if let Some(capture) = &window.capture {
        capture.signals.diagnostic.store(false, Ordering::Relaxed);
        capture.signals.held.store(false, Ordering::Relaxed);
        if restore_auto {
            capture.signals.automatic.store(true, Ordering::Relaxed);
        }
    }
    window.playback.interrupt();
}

/// Asks the host to stop the running turn for the active companion.
pub(super) fn stop_response(window: &mut Window) {
    if !window.companion.is_empty() {
        window.submit(Action::Stop(w::StopRequest {
            id: window.companion.clone(),
            ..Default::default()
        }));
    }
}
