use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::Instant,
};
use windows::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, INFINITE, SetEvent},
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

#[derive(Debug)]
pub struct MessagePump(OwnedHandle);

impl MessagePump {
    pub fn new() -> windows::core::Result<Self> {
        // SAFETY: creates an unnamed event with default security and no borrowed handles.
        let event = unsafe { CreateEventW(None, true, false, None)? };
        // SAFETY: the successful call transferred ownership of this handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(event.0) }))
    }

    pub fn stop(&self) -> windows::core::Result<()> {
        // SAFETY: self owns the event handle throughout this call.
        unsafe { SetEvent(self.event()) }
    }

    fn event(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// Dispatches this thread's window messages until the deadline or a stop signal.
    /// Returns true when the deadline was reached.
    pub fn run_until(&self, deadline: Option<Instant>) -> windows::core::Result<bool> {
        loop {
            let timeout = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(true);
                    }
                    (remaining.as_millis().max(1).min(u128::from(INFINITE - 1))) as u32
                }
                None => INFINITE,
            };
            // SAFETY: the handle stays open, and this waits on the calling thread's own queue.
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&[self.event()]),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if result == WAIT_OBJECT_0 {
                return Ok(false);
            }
            if result == WAIT_TIMEOUT {
                continue;
            }
            if result.0 != WAIT_OBJECT_0.0 + 1 {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_pump_waits_for_a_deadline_and_accepts_a_cross_thread_stop() -> anyhow::Result<()> {
        let pump = MessagePump::new()?;
        assert!(pump.run_until(Some(Instant::now() + Duration::from_millis(10)))?);
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| pump.stop());
            assert!(!pump.run_until(Some(Instant::now() + Duration::from_secs(1)))?);
            stop.join().expect("signal thread panicked")
        })?;
        Ok(())
    }
}
