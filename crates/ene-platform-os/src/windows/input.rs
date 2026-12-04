//! Maps desktop input actions to a single Windows input batch.
use super::{check_target, foreground_monitor};
use crate::computer::{Click, Input, UncertainInput};
use anyhow::{Context as _, Result, bail, ensure};
use windows::Win32::UI::Input::KeyboardAndMouse as input;
use windows::Win32::UI::WindowsAndMessaging as window;

fn virtual_key(name: &str) -> Option<input::VIRTUAL_KEY> {
    Some(match name {
        "Enter" => input::VK_RETURN,
        "Tab" => input::VK_TAB,
        "Escape" => input::VK_ESCAPE,
        "Backspace" => input::VK_BACK,
        "Delete" => input::VK_DELETE,
        "Home" => input::VK_HOME,
        "End" => input::VK_END,
        "PageUp" => input::VK_PRIOR,
        "PageDown" => input::VK_NEXT,
        "ArrowUp" => input::VK_UP,
        "ArrowDown" => input::VK_DOWN,
        "ArrowLeft" => input::VK_LEFT,
        "ArrowRight" => input::VK_RIGHT,
        "Space" => input::VK_SPACE,
        _ => return None,
    })
}

/// Applies a batch after checking that the captured desktop and target are still current.
pub(crate) fn apply_input(
    focus: u64,
    tick: u32,
    action: &Input,
    coordinates: Option<(i32, i32)>,
    permitted: impl FnOnce() -> bool,
) -> Result<()> {
    let mut events = Vec::new();
    let target = batch(action, coordinates, &mut events)?;
    check_target(target, focus)?;
    let current = foreground_monitor()?;
    ensure!(
        current.focus == focus && current.input_tick == tick,
        "screen focus or user activity changed; take a new screenshot"
    );
    ensure!(permitted(), "desktop input permission expired");
    let sent = send_input(&events);
    if sent == events.len() {
        return Ok(());
    }
    ensure!(sent != 0, "Windows rejected the input");
    // Each press is immediately paired with its release.
    if let Some(release) = events.get(sent).filter(|event| is_release(event)) {
        send_input(std::slice::from_ref(release));
    }
    Err(UncertainInput.into())
}

/// Appends the events for `action` and returns the point it targets, if any.
fn batch(
    action: &Input,
    coordinates: Option<(i32, i32)>,
    events: &mut Vec<input::INPUT>,
) -> Result<Option<(i32, i32)>> {
    let point = || coordinates.context("point is missing");
    Ok(match action {
        Input::Move { .. } => {
            let point = point()?;
            events.push(movement(point)?);
            Some(point)
        }
        Input::Click { button, .. } => {
            let point = point()?;
            let (down, up) = match button {
                Click::Left | Click::Double => {
                    (input::MOUSEEVENTF_LEFTDOWN, input::MOUSEEVENTF_LEFTUP)
                }
                Click::Right => (input::MOUSEEVENTF_RIGHTDOWN, input::MOUSEEVENTF_RIGHTUP),
            };
            events.push(movement(point)?);
            events.extend([mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)]);
            if matches!(button, Click::Double) {
                events.extend([mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)]);
            }
            Some(point)
        }
        Input::Scroll { steps, .. } => {
            let point = point()?;
            events.push(movement(point)?);
            events.push(mouse(
                input::MOUSEEVENTF_WHEEL,
                0,
                0,
                steps.saturating_mul(120) as u32,
            ));
            Some(point)
        }
        Input::TypeText { text, .. } => {
            for code in text.encode_utf16() {
                events.extend(pair(input::VIRTUAL_KEY(0), code, input::KEYEVENTF_UNICODE));
            }
            None
        }
        Input::Key { key, .. } => {
            let key = virtual_key(key).context("unsupported key")?;
            let flags = match key {
                input::VK_LEFT
                | input::VK_RIGHT
                | input::VK_UP
                | input::VK_DOWN
                | input::VK_DELETE
                | input::VK_HOME
                | input::VK_END
                | input::VK_PRIOR
                | input::VK_NEXT => input::KEYEVENTF_EXTENDEDKEY,
                _ => input::KEYBD_EVENT_FLAGS(0),
            };
            events.extend(pair(key, 0, flags));
            None
        }
        Input::Screenshot => bail!("screenshot is not an input action"),
    })
}

fn movement((x, y): (i32, i32)) -> Result<input::INPUT> {
    // SAFETY: each metric is queried by its system-defined integer identifier.
    let metric = |id| unsafe { window::GetSystemMetrics(id) };
    let left = metric(window::SM_XVIRTUALSCREEN);
    let top = metric(window::SM_YVIRTUALSCREEN);
    let width = metric(window::SM_CXVIRTUALSCREEN);
    let height = metric(window::SM_CYVIRTUALSCREEN);
    let axis = |position, start, end| -> Result<i32> {
        ensure!(
            (start..end).contains(&position) && end - start <= 65536,
            "the pointer position cannot be addressed on the current desktop"
        );
        Ok(((2 * i64::from(position - start) + 1) * 65536 / (2 * i64::from(end - start))) as i32)
    };
    Ok(mouse(
        input::MOUSEEVENTF_MOVE | input::MOUSEEVENTF_ABSOLUTE | input::MOUSEEVENTF_VIRTUALDESK,
        axis(x, left, left.saturating_add(width))?,
        axis(y, top, top.saturating_add(height))?,
        0,
    ))
}

fn mouse(flags: input::MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) -> input::INPUT {
    input::INPUT {
        r#type: input::INPUT_MOUSE,
        Anonymous: input::INPUT_0 {
            mi: input::MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn pair(key: input::VIRTUAL_KEY, scan: u16, flags: input::KEYBD_EVENT_FLAGS) -> [input::INPUT; 2] {
    [flags, flags | input::KEYEVENTF_KEYUP].map(|dw_flags| input::INPUT {
        r#type: input::INPUT_KEYBOARD,
        Anonymous: input::INPUT_0 {
            ki: input::KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: dw_flags,
                ..Default::default()
            },
        },
    })
}

fn send_input(events: &[input::INPUT]) -> usize {
    // SAFETY: `events` is a live slice and its length is passed in bytes as
    // `SendInput` requires; the OS copies the events before returning.
    unsafe { input::SendInput(events, std::mem::size_of::<input::INPUT>() as i32) as usize }
}

fn is_release(event: &input::INPUT) -> bool {
    match event.r#type {
        // SAFETY: the event's type tag selects the `ki` member, which is the
        // invariant `INPUT` requires of any correctly constructed value.
        input::INPUT_KEYBOARD => unsafe {
            event.Anonymous.ki.dwFlags.contains(input::KEYEVENTF_KEYUP)
        },
        // SAFETY: as above, for the `mi` member.
        input::INPUT_MOUSE => unsafe {
            matches!(
                event.Anonymous.mi.dwFlags,
                input::MOUSEEVENTF_LEFTUP | input::MOUSEEVENTF_RIGHTUP
            )
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_key_name_has_a_virtual_key() {
        for name in crate::computer::KEYS {
            assert!(super::virtual_key(name).is_some(), "{name}");
        }
        assert!(super::virtual_key("F13").is_none());
    }
}
