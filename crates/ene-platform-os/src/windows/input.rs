//! Maps desktop input actions to a single Windows input batch.
use super::{check_target, foreground_monitor};
use windows::Win32::UI::Input::KeyboardAndMouse as input;
use windows::Win32::UI::WindowsAndMessaging as window;

/// A desktop point in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug)]
pub enum Button {
    Left,
    Right,
    Double,
}

macro_rules! keys {
    ($($key:ident => $vk:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug)]
        pub enum Key { $($key),+ }

        impl Key {
            pub fn parse(name: &str) -> Option<Self> {
                match name { $(stringify!($key) => Some(Self::$key),)+ _ => None }
            }

            fn virtual_key(self) -> input::VIRTUAL_KEY {
                match self { $(Self::$key => input::$vk),+ }
            }
        }
    };
}

keys! {
    Enter => VK_RETURN,
    Tab => VK_TAB,
    Escape => VK_ESCAPE,
    Backspace => VK_BACK,
    Delete => VK_DELETE,
    Home => VK_HOME,
    End => VK_END,
    PageUp => VK_PRIOR,
    PageDown => VK_NEXT,
    ArrowUp => VK_UP,
    ArrowDown => VK_DOWN,
    ArrowLeft => VK_LEFT,
    ArrowRight => VK_RIGHT,
    Space => VK_SPACE,
}

/// Input to apply after observing the current desktop.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    Move(Point),
    Click { point: Point, button: Button },
    Scroll { point: Point, steps: i32 },
    Text(&'a str),
    Key(Key),
}

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("screen focus or user activity changed; take a new screenshot")]
    Changed,
    #[error("the pointer position cannot be addressed on the current desktop")]
    PointerUnavailable,
    #[error("Windows rejected the input")]
    Rejected,
    #[error("Windows accepted only part of the input; outcome unknown, do not retry it")]
    Partial,
}

/// Applies a batch after checking that the captured desktop and target are still current.
pub fn apply_input(
    focus: u64,
    tick: u32,
    action: Input<'_>,
    permitted: impl FnOnce() -> bool,
) -> anyhow::Result<()> {
    let mut events = Vec::new();
    let target = match action {
        Input::Move(point) => {
            events.push(movement(point)?);
            Some(point)
        }
        Input::Click { point, button } => {
            let (down, up) = match button {
                Button::Left | Button::Double => {
                    (input::MOUSEEVENTF_LEFTDOWN, input::MOUSEEVENTF_LEFTUP)
                }
                Button::Right => (input::MOUSEEVENTF_RIGHTDOWN, input::MOUSEEVENTF_RIGHTUP),
            };
            events.push(movement(point)?);
            events.extend([mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)]);
            if matches!(button, Button::Double) {
                events.extend([mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)]);
            }
            Some(point)
        }
        Input::Scroll { point, steps } => {
            events.push(movement(point)?);
            events.push(mouse(
                input::MOUSEEVENTF_WHEEL,
                0,
                0,
                steps.saturating_mul(120) as u32,
            ));
            Some(point)
        }
        Input::Text(text) => {
            for code in text.encode_utf16() {
                events.extend(pair(input::VIRTUAL_KEY(0), code, input::KEYEVENTF_UNICODE));
            }
            None
        }
        Input::Key(key) => {
            let key = key.virtual_key();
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
    };
    check_target(target.map(|point| (point.x, point.y)), focus)?;
    let current = foreground_monitor()?;
    if current.focus != focus || current.input_tick != tick {
        return Err(InputError::Changed.into());
    }
    anyhow::ensure!(permitted(), "desktop input permission expired");
    let sent = send_input(&events);
    if sent == events.len() {
        return Ok(());
    }
    if sent == 0 {
        return Err(InputError::Rejected.into());
    }
    // Each press is immediately paired with its release.
    if let Some(release) = events.get(sent).filter(|event| is_release(event)) {
        send_input(std::slice::from_ref(release));
    }
    Err(InputError::Partial.into())
}

fn movement(point: Point) -> Result<input::INPUT, InputError> {
    // SAFETY: each metric is queried by its system-defined integer identifier.
    let metric = |id| unsafe { window::GetSystemMetrics(id) };
    let left = metric(window::SM_XVIRTUALSCREEN);
    let top = metric(window::SM_YVIRTUALSCREEN);
    let width = metric(window::SM_CXVIRTUALSCREEN);
    let height = metric(window::SM_CYVIRTUALSCREEN);
    let axis = |position, start, end| -> Result<i32, InputError> {
        if !(start..end).contains(&position) || end - start > 65536 {
            return Err(InputError::PointerUnavailable);
        }
        Ok(((2 * i64::from(position - start) + 1) * 65536 / (2 * i64::from(end - start))) as i32)
    };
    Ok(mouse(
        input::MOUSEEVENTF_MOVE | input::MOUSEEVENTF_ABSOLUTE | input::MOUSEEVENTF_VIRTUALDESK,
        axis(point.x, left, left.saturating_add(width))?,
        axis(point.y, top, top.saturating_add(height))?,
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
