use std::time::Instant;
use windows::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::INFINITE,
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

/// Dispatches this thread's window messages until the deadline or `WM_QUIT`.
/// Returns true when the deadline was reached.
pub(crate) fn run_until(deadline: Instant) -> windows::core::Result<bool> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(true);
        }
        let timeout = (remaining.as_millis().max(1).min(u128::from(INFINITE - 1))) as u32;
        // SAFETY: no handles are passed, and this waits on the calling thread's own queue.
        let result =
            unsafe { MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
        if result == WAIT_TIMEOUT {
            continue;
        }
        if result != WAIT_OBJECT_0 {
            return Err(windows::core::Error::from_thread());
        }
        let mut message = MSG::default();
        // SAFETY: the message buffer is live and writable.
        if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            continue;
        }
        if message.message == WM_QUIT {
            return Ok(false);
        }
        // SAFETY: PeekMessageW initialized the retrieved message.
        let _translated = unsafe { TranslateMessage(&message) };
        // SAFETY: dispatches the retrieved message on its owning thread.
        unsafe { DispatchMessageW(&message) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_pump_waits_for_its_deadline() -> anyhow::Result<()> {
        assert!(run_until(Instant::now() + Duration::from_millis(10))?);
        Ok(())
    }
}
