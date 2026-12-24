//! The message loop of a thread that owns windows.

use std::time::Instant;
use windows::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::INFINITE,
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage,
    },
};

/// Dispatches this thread's window messages until the deadline.
pub(crate) fn pump_until(deadline: Instant) -> windows::core::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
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
        let deadline = Instant::now() + Duration::from_millis(10);
        pump_until(deadline)?;
        assert!(Instant::now() >= deadline);
        Ok(())
    }
}
