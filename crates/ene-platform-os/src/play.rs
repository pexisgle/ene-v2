//! Driving one window from the front, with the real pointer and keyboard.
//!
//! Windows sends nothing to a game in the background, and the cua driver's
//! foreground delivery cannot hold a key, cannot hold a button, and never looks
//! at what is under the pointer. This module does its own: it checks the window
//! it aims at immediately before every batch it sends, lets go of everything it
//! holds on every way out, and comes back with a picture of the client area, so
//! the model sees what it just did.

use ::windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{ClientToScreen, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromRect},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{
        AttachThreadInput, GetCurrentThreadId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::{
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
            KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC,
            MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
            MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
            MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
        },
        WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId,
            IsIconic, IsWindow, IsWindowVisible, SW_RESTORE, SetCursorPos, SetForegroundWindow,
            ShowWindow, WindowFromPoint,
        },
    },
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use image::RgbImage;
use std::time::{Duration, Instant};

/// The most steps one call may hold.
const STEPS: usize = 20;
/// The longest one step may hold, in milliseconds.
const LONGEST: u32 = 5_000;
/// The most a call may hold in total, in milliseconds.
const TOTAL: u32 = 10_000;
/// How long a key or a button is held when a step does not say.
pub const HOLD: u32 = 80;
/// How long a look takes when a step does not say.
pub const LOOK: u32 = 200;
/// The most keys one step holds together.
const KEYS: usize = 4;
/// Everything held is checked this often, in milliseconds.
const TICK: u32 = 25;
/// A click waits this long after arriving, so the window has seen the pointer.
const SETTLE: u32 = 30;
/// How long a window may take to come to the front.
const FRONT: u32 = 500;
/// The picture is taken this long after the last step, so what it caused shows.
const AFTER: u32 = 150;
/// What one wheel notch is worth, as Windows counts it.
const NOTCH: i32 = 120;
/// The key Windows assigns to no function, sent to receive the front.
const SPARE: u16 = 0xE8;

/// The message every refusal of an elevated window carries.
const ELEVATED: &str = "that window runs elevated and ene does not, and Windows drops such input \
                        without a word: ask the user to run ene as administrator, or choose another \
                        window";

/// A key of the explicit list a step may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key(u16);

impl Key {
    /// The key a step names, or why this desktop will not press it.
    pub fn parse(name: &str) -> Result<Self> {
        let lower = name.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "win" | "lwin" | "rwin" | "windows" | "super" | "meta" | "cmd"
        ) {
            bail!("the Windows key is refused: its shortcuts leave the window and can reach ene");
        }
        let code = code(&lower).with_context(|| {
            format!(
                "unknown key \"{name}\": name a letter, a digit, a punctuation key, or one of \
                 space, enter, tab, escape, backspace, delete, insert, home, end, pageup, \
                 pagedown, up, down, left, right, f1 to f12, shift, ctrl, alt"
            )
        })?;
        Ok(Self(code))
    }

    /// Whether Windows names this key as an extended one, so a game reads the
    /// arrow it is and not its numpad twin.
    fn extended(self) -> bool {
        matches!(self.0, 0x21..=0x28 | 0x2D | 0x2E)
    }

    const ALT: Self = Self(0x12);
    const CTRL: Self = Self(0x11);
    const TAB: Self = Self(0x09);
    const ESCAPE: Self = Self(0x1B);
}

/// The virtual-key code of a name, or `None` when there is no such key.
fn code(name: &str) -> Option<u16> {
    let named = match name {
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "escape" | "esc" => 0x1B,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page_up" => 0x21,
        "pagedown" | "page_down" => 0x22,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "shift" => 0x10,
        "ctrl" | "control" => 0x11,
        "alt" => 0x12,
        _ => match name.strip_prefix('f').map(str::parse::<u16>) {
            Some(Ok(number @ 1..=12)) => 0x6F + number,
            _ => return one(name),
        },
    };
    Some(named)
}

/// A letter, a digit or a punctuation key, by the character on it.
fn one(name: &str) -> Option<u16> {
    let mut chars = name.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match first {
        'a'..='z' => (first as u16) - 32,
        '0'..='9' => first as u16,
        ',' => 0xBC,
        '.' => 0xBE,
        '/' => 0xBF,
        ';' => 0xBA,
        '\'' => 0xDE,
        '[' => 0xDB,
        ']' => 0xDD,
        '\\' => 0xDC,
        '`' => 0xC0,
        '-' => 0xBD,
        '=' => 0xBB,
        _ => return None,
    })
}

/// The pointer button a click presses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    /// The button a step names, or why this desktop will not press it.
    pub fn parse(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            other => bail!("unknown mouse button \"{other}\": name left, right or middle"),
        }
    }
}

/// One thing a call does, in the pixels of the last picture it returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Holds these keys together for `ms`, then lets them go.
    Keys {
        keys: Vec<Key>,
        ms: u32,
    },
    /// Moves to `at`, presses `button` for `ms`, sliding to `to` when it is given.
    Click {
        at: (i32, i32),
        button: Button,
        ms: u32,
        to: Option<(i32, i32)>,
    },
    /// Moves the pointer to `to`.
    Move {
        to: (i32, i32),
    },
    /// Turns the mouse by its own sensor, a little at a time over `ms`.
    Look {
        by: (i32, i32),
        ms: u32,
    },
    /// Wheel notches; negative turns away from the user.
    Scroll {
        notches: i32,
    },
    Wait {
        ms: u32,
    },
}

impl Step {
    /// How long this step holds something still, and whether it may hold that
    /// long at all.
    fn held(&self) -> Result<u32> {
        let (ms, what) = match self {
            Self::Keys { keys, ms } => {
                ensure!(
                    !keys.is_empty() && keys.len() <= KEYS,
                    "hold between one and {KEYS} keys together"
                );
                combination(keys)?;
                (*ms, "keys")
            }
            Self::Click { ms, .. } => (*ms, "a button"),
            Self::Look { by, ms } => {
                ensure!(*by != (0, 0), "a look says how far the mouse turns");
                (*ms, "a look")
            }
            Self::Wait { ms } => (*ms, "a wait"),
            Self::Move { .. } | Self::Scroll { .. } => return Ok(0),
        };
        ensure!(
            ms <= LONGEST,
            "{what} holds for at most {LONGEST} ms, not {ms}"
        );
        Ok(ms)
    }
}

/// Refuses a combination that leaves the window, since that is not this
/// window's input any more.
fn combination(keys: &[Key]) -> Result<()> {
    let has = |key: Key| keys.contains(&key);
    if has(Key::ALT) && has(Key::TAB) {
        bail!("alt+tab switches to another window, which leaves the target");
    }
    if has(Key::ALT) && has(Key::ESCAPE) {
        bail!("alt+escape switches to another window, which leaves the target");
    }
    if has(Key::CTRL) && has(Key::ESCAPE) {
        bail!("ctrl+escape opens the start menu, which leaves the target");
    }
    Ok(())
}

/// One call: the window it plays, and what it does while it is in front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub pid: u32,
    pub window: u64,
    /// Whether the call may bring the window to the front.
    pub front: bool,
    pub steps: Vec<Step>,
}

impl Request {
    /// Checks the whole list, so that nothing is sent before it is known to be
    /// something this desktop will carry out.
    pub fn new(pid: u32, window: u64, front: bool, steps: Vec<Step>) -> Result<Self> {
        ensure!(pid != 0, "name the process the window belongs to");
        ensure!(window != 0, "name the window to play in");
        ensure!(
            steps.len() <= STEPS,
            "at most {STEPS} steps at a time: split the work into calls"
        );
        let mut total = 0u32;
        for step in &steps {
            total = total.saturating_add(step.held()?);
        }
        ensure!(
            total <= TOTAL,
            "the steps hold for {total} ms together, and one call may hold for {TOTAL} ms"
        );
        Ok(Self {
            pid,
            window,
            front,
            steps,
        })
    }
}

/// Where a picture came from, so a coordinate the model gives in it can be
/// turned back into a place in the window.
///
/// The window's own place on the screen is deliberately not part of this: a
/// window that was dragged or moved without being resized would keep a stale
/// origin, and the next click would land where the window used to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    /// The client area's size, in physical pixels.
    pub client: (u32, u32),
    /// The client-area point the picture's top-left pixel shows.
    pub clip: (i32, i32),
    /// How much of the client area the picture shows, in client pixels.
    pub shown: (u32, u32),
    /// The picture's size, in the pixels the model sees.
    pub size: (u32, u32),
}

impl Picture {
    /// The point of the client area a pixel of this picture shows, or `None`
    /// when the pixel is outside it.
    #[must_use]
    pub fn client_point(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let inside =
            |pixel: i32, size: u32| pixel >= 0 && u32::try_from(pixel).is_ok_and(|p| p < size);
        if !inside(x, self.size.0) || !inside(y, self.size.1) {
            return None;
        }
        let along = |pixel: i32, size: u32, shown: u32| {
            i64::from(pixel) * i64::from(shown) / i64::from(size)
        };
        let left = i64::from(self.clip.0) + along(x, self.size.0, self.shown.0);
        let top = i64::from(self.clip.1) + along(y, self.size.1, self.shown.1);
        Some((i32::try_from(left).ok()?, i32::try_from(top).ok()?))
    }
}

/// What must stay true while a call runs, asked again before every batch, and
/// whom the call must not touch at all.
pub struct Rules<'a> {
    /// The run was cancelled.
    pub stopped: &'a dyn Fn() -> bool,
    /// An approval card or the settings waits for the user.
    pub asked: &'a dyn Fn() -> bool,
    /// Whether ene is this process, or started it.
    pub owns: &'a dyn Fn(u32) -> bool,
}

impl std::fmt::Debug for Rules<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rules")
    }
}

/// What a call did, and what the client area looked like afterwards.
#[derive(Debug)]
pub struct Played {
    /// How many steps ran to their end.
    pub steps: usize,
    pub picture: Picture,
    pub pixels: RgbImage,
}

/// Plays `request` on this desktop.
pub fn play(request: &Request, seen: Option<Picture>, rules: &Rules<'_>) -> Result<Played> {
    // Nothing of ene's own may take a click while a game has the front.
    let _through = crate::window::PointerThrough::take();
    crate::windows::physical(|| {
        let mut screen = Screen::new()?;
        drive(&mut screen, request, seen, rules)
    })
}

/// A rectangle of the virtual screen, in physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Rect {
    fn right(self) -> i32 {
        self.x.saturating_add_unsigned(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add_unsigned(self.height)
    }
}

/// The part of two rectangles that is in both, which may be empty.
fn overlap(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    Rect {
        x,
        y,
        width: u32::try_from(right - x).unwrap_or(0),
        height: u32::try_from(bottom - y).unwrap_or(0),
    }
}

/// What a picture of a window would cover.
#[derive(Clone, Copy, Debug)]
struct View {
    /// The whole client area.
    client: Rect,
    /// The part of it one monitor holds, which is what a picture can show.
    shown: Rect,
}

/// One event this module injects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Key(Key, bool),
    Button(Button, bool),
    /// The pointer is at this screen point.
    To((i32, i32)),
    /// The mouse turned itself by this much.
    By((i32, i32)),
    /// Wheel notches; negative turns away from the user.
    Wheel(i32),
}

/// The desktop a call drives: Windows here, a fake with a clock in the tests.
trait Deck {
    /// The clock every wait is measured on.
    fn now(&self) -> Instant;
    fn sleep(&mut self, wait: Duration);
    /// The window in front, as Windows names it — unless it is minimised, which
    /// Windows may still call the front window: nobody sees a minimised window,
    /// so it is not in front for a call.
    fn front(&self) -> Option<u64>;
    /// The top-level window at a screen point.
    fn root_at(&self, point: (i32, i32)) -> Option<u64>;
    /// Where the pointer is.
    fn pointer(&self) -> Option<(i32, i32)>;
    /// Whether this window is still one this desktop may drive.
    fn target(&self, window: u64, pid: u32) -> Result<()>;
    /// Brings `window` to the front, restoring it first when it is minimised.
    fn raise(&mut self, window: u64) -> Result<()>;
    fn view(&self, window: u64) -> Result<View>;
    /// Captures `region` of the screen, without ene's own windows in it.
    fn grab(&mut self, region: Rect) -> Result<RgbImage>;
    fn send(&mut self, events: &[Event]) -> Result<()>;
}

/// A step with the model's pixels turned into places on the screen.
#[derive(Clone, Debug)]
enum Resolved {
    Keys {
        keys: Vec<Key>,
        ms: u32,
    },
    Click {
        at: (i32, i32),
        button: Button,
        ms: u32,
        to: Option<(i32, i32)>,
    },
    Move {
        to: (i32, i32),
    },
    Look {
        by: (i32, i32),
        ms: u32,
    },
    Scroll {
        notches: i32,
    },
    Wait {
        ms: u32,
    },
}

/// Drives one call: the checks before every batch, the steps themselves, and
/// the picture afterwards.
fn drive(
    deck: &mut dyn Deck,
    request: &Request,
    seen: Option<Picture>,
    rules: &Rules<'_>,
) -> Result<Played> {
    ensure!(
        !(rules.owns)(request.pid),
        "ene and the processes it started are off limits: their windows are the approval cards, \
         the settings and this desktop"
    );
    deck.target(request.window, request.pid)?;
    front(deck, request, rules)?;
    let area = deck.view(request.window)?.client;
    let steps = resolve(request, seen, area)?;
    let total = steps.len();
    let done = {
        let mut runner = Runner {
            deck,
            rules,
            window: request.window,
            held: Held::default(),
            done: 0,
            total,
        };
        runner.perform(&steps)?;
        runner.done
    };
    let (view, pixels) = read(deck, request, rules).map_err(|error| match done {
        // Nothing was sent, so the reason is the whole of it.
        0 => error,
        // The steps ran; a reason on its own would read as a call that did
        // nothing, and the user would be told no key was pressed.
        ran => anyhow!("all {ran} steps ran, but there is no picture of the result: {error:#}"),
    })?;
    let size = pixels.dimensions();
    Ok(Played {
        steps: done,
        // Where the picture is now: the client area may have moved or changed
        // size while the call ran.
        picture: Picture {
            client: (view.client.width, view.client.height),
            clip: (view.shown.x - view.client.x, view.shown.y - view.client.y),
            shown: (view.shown.width, view.shown.height),
            size,
        },
        pixels,
    })
}

/// Reads the picture a call comes back with, once the checks say the pixels are
/// the target's.
fn read(deck: &mut dyn Deck, request: &Request, rules: &Rules<'_>) -> Result<(View, RgbImage)> {
    // What the last step caused has to be on screen before it is read.
    deck.sleep(Duration::from_millis(u64::from(AFTER)));
    // The window may have lost the front while the call ran, and then a picture
    // would be of somebody else's screen, on its way to the model's provider.
    still_there(deck, request, rules)?;
    let view = deck.view(request.window)?;
    let pixels = deck.grab(view.shown)?;
    // The same again: a capture takes a while, and the pixels are of the wrong
    // window if the front changed under it. They are dropped with this error.
    still_there(deck, request, rules)?;
    Ok((view, pixels))
}

/// Brings the window to the front when the call asks for it, and refuses when
/// the call does not.
fn front(deck: &mut dyn Deck, request: &Request, rules: &Rules<'_>) -> Result<()> {
    if deck.front() == Some(request.window) {
        return Ok(());
    }
    if !request.front {
        bail!(
            "the window is not in front: pass front: true once the user agrees, or ask the user \
             to click the window"
        );
    }
    // A call that was stopped, or that waits for the user, must not take the
    // front of their screen: coming to the front is worth nothing then, and it
    // would move whatever they are doing out of the way.
    if (rules.stopped)() {
        bail!("cancelled before the window was brought to the front");
    }
    if (rules.asked)() {
        bail!("the user is answering an approval card or in the settings: wait for their answer");
    }
    deck.raise(request.window)?;
    let until = deck.now() + Duration::from_millis(u64::from(FRONT));
    loop {
        if (rules.stopped)() {
            bail!("cancelled while bringing the window to the front");
        }
        if (rules.asked)() {
            bail!(
                "the user is answering an approval card or in the settings: wait for their answer"
            );
        }
        if deck.front() == Some(request.window) {
            return Ok(());
        }
        ensure!(
            deck.now() < until,
            "the window did not come to the front: ask the user to click it"
        );
        deck.sleep(Duration::from_millis(10));
    }
}

/// Whether the window may still be read: the run is wanted, nobody waits for
/// the user, and the target is still the window in front.
///
/// Reading is where the picture is taken, and a picture of another application
/// would reach the model's provider, so this is asked again just before and
/// just after the capture.
fn still_there(deck: &dyn Deck, request: &Request, rules: &Rules<'_>) -> Result<()> {
    if (rules.stopped)() {
        bail!("cancelled before the picture was taken");
    }
    if (rules.asked)() {
        bail!("the user is answering an approval card or in the settings: wait for their answer");
    }
    if deck.front() != Some(request.window) {
        bail!(
            "the user switched away from the window before its picture was taken; do not bring \
             it back with front: true unless the user agrees"
        );
    }
    Ok(())
}

/// Turns the model's pixels into places on the screen, once, before anything
/// is sent.
fn resolve(request: &Request, seen: Option<Picture>, area: Rect) -> Result<Vec<Resolved>> {
    request
        .steps
        .iter()
        .map(|step| {
            Ok(match step {
                Step::Keys { keys, ms } => Resolved::Keys {
                    keys: keys.clone(),
                    ms: *ms,
                },
                Step::Click { at, button, ms, to } => Resolved::Click {
                    at: pixel(seen, area, *at)?,
                    button: *button,
                    ms: *ms,
                    to: to.map(|to| pixel(seen, area, to)).transpose()?,
                },
                Step::Move { to } => Resolved::Move {
                    to: pixel(seen, area, *to)?,
                },
                Step::Look { by, ms } => Resolved::Look { by: *by, ms: *ms },
                Step::Scroll { notches } => Resolved::Scroll { notches: *notches },
                Step::Wait { ms } => Resolved::Wait { ms: *ms },
            })
        })
        .collect()
}

/// The screen point one of the model's pixels points at, in the window as it is
/// now: the client area's place is read from the window, never remembered.
fn pixel(seen: Option<Picture>, area: Rect, point: (i32, i32)) -> Result<(i32, i32)> {
    let seen = seen.context("look first: call play without steps and give x,y in its picture")?;
    ensure!(
        seen.client == (area.width, area.height),
        "the window's client area is now {}x{} and the picture showed {}x{}: look first: call play \
         without steps",
        area.width,
        area.height,
        seen.client.0,
        seen.client.1
    );
    let (left, top) = seen
        .client_point(point.0, point.1)
        .context("x,y is outside the picture: look first: call play without steps")?;
    Ok((area.x.saturating_add(left), area.y.saturating_add(top)))
}

/// Everything a call holds, so a way out can let go of all of it.
#[derive(Default)]
struct Held {
    keys: Vec<Key>,
    buttons: Vec<Button>,
}

/// One call in progress. Dropping it lets go of everything it holds, whether it
/// ended, was cancelled or panicked.
struct Runner<'a> {
    deck: &'a mut dyn Deck,
    rules: &'a Rules<'a>,
    window: u64,
    held: Held,
    done: usize,
    total: usize,
}

impl Drop for Runner<'_> {
    fn drop(&mut self) {
        let mut events = Vec::new();
        for key in self.held.keys.iter().rev() {
            events.push(Event::Key(*key, false));
        }
        for button in self.held.buttons.iter().rev() {
            events.push(Event::Button(*button, false));
        }
        if !events.is_empty() {
            let _released = self.deck.send(&events);
        }
    }
}

impl Runner<'_> {
    fn perform(&mut self, steps: &[Resolved]) -> Result<()> {
        for step in steps {
            match step {
                Resolved::Keys { keys, ms } => self.keys(keys, *ms)?,
                Resolved::Click { at, button, ms, to } => self.click(*at, *button, *ms, *to)?,
                Resolved::Move { to } => {
                    self.alive()?;
                    self.sent(&[Event::To(*to)])?;
                }
                Resolved::Look { by, ms } => self.look(*by, *ms)?,
                Resolved::Scroll { notches } => self.scroll(*notches)?,
                Resolved::Wait { ms } => self.hold(*ms)?,
            }
            self.done += 1;
        }
        Ok(())
    }

    /// What stopped the call, and in which step. That step may have pressed
    /// something already, so it is not reported as one that did nothing.
    fn stop(&self, why: impl std::fmt::Display) -> anyhow::Error {
        anyhow!(
            "stopped in step {} of {}, which may have run in part: {why}",
            self.done + 1,
            self.total
        )
    }

    /// The run is still wanted, and nobody is waiting on an answer.
    fn alive(&self) -> Result<()> {
        if (self.rules.stopped)() {
            return Err(self.stop("the run was cancelled"));
        }
        if (self.rules.asked)() {
            return Err(self
                .stop("the user is answering an approval card or in the settings; wait for them"));
        }
        Ok(())
    }

    /// The same, and the target is still the window in front.
    fn aimed(&self) -> Result<()> {
        self.alive()?;
        if self.deck.front() != Some(self.window) {
            return Err(self.stop(
                "the user switched away from the window; do not bring it back with front: true \
                 unless the user agrees",
            ));
        }
        Ok(())
    }

    /// The same, and the window under `point` is the target, so a button or the
    /// wheel reaches no other window — ene's own above all. `elsewhere` says
    /// what to do about it.
    fn on_target(&self, point: (i32, i32), elsewhere: &str) -> Result<()> {
        self.aimed()?;
        if self.deck.root_at(point) != Some(self.window) {
            return Err(self.stop(format!(
                "another window is under the pointer at {},{}: {elsewhere}",
                point.0, point.1
            )));
        }
        Ok(())
    }

    /// Sends one batch, or reports that the call stopped there.
    fn sent(&mut self, events: &[Event]) -> Result<()> {
        let sent = self.deck.send(events);
        sent.map_err(|error| self.stop(format!("{error:#}")))
    }

    fn keys(&mut self, keys: &[Key], ms: u32) -> Result<()> {
        // Keys go to the window in front, wherever the pointer happens to rest,
        // so a windowed game is played with the mouse parked outside it.
        self.aimed()?;
        // What may be down is held here first, so a fault after this point
        // still lets go of it, even when the batch that pressed it never
        // came back.
        let down: Vec<Event> = keys.iter().map(|key| Event::Key(*key, true)).collect();
        self.held.keys.extend_from_slice(keys);
        self.sent(&down)?;
        self.hold(ms)?;
        self.held.keys.retain(|held| !keys.contains(held));
        let up: Vec<Event> = keys
            .iter()
            .rev()
            .map(|key| Event::Key(*key, false))
            .collect();
        self.sent(&up)
    }

    fn click(
        &mut self,
        at: (i32, i32),
        button: Button,
        ms: u32,
        to: Option<(i32, i32)>,
    ) -> Result<()> {
        self.alive()?;
        self.sent(&[Event::To(at)])?;
        // The window has to have seen the pointer before the button goes down.
        self.hold(SETTLE)?;
        self.on_target(
            at,
            "nothing was pressed: the click would land on that window",
        )?;
        self.held.buttons.push(button);
        self.sent(&[Event::Button(button, true)])?;
        self.sliding(at, to, ms)?;
        self.held.buttons.retain(|held| *held != button);
        self.sent(&[Event::Button(button, false)])
    }

    fn look(&mut self, by: (i32, i32), ms: u32) -> Result<()> {
        let start = self.deck.now();
        let span = Duration::from_millis(u64::from(ms));
        let mut turned = (0, 0);
        loop {
            self.aimed()?;
            let elapsed = self.deck.now().saturating_duration_since(start);
            if elapsed >= span {
                break;
            }
            let here = along((0, 0), by, elapsed, span);
            if here != turned {
                self.sent(&[Event::By((here.0 - turned.0, here.1 - turned.1))])?;
                turned = here;
            }
            self.deck
                .sleep((span - elapsed).min(Duration::from_millis(u64::from(TICK))));
        }
        let rest = (by.0 - turned.0, by.1 - turned.1);
        if rest != (0, 0) {
            self.sent(&[Event::By(rest)])?;
        }
        Ok(())
    }

    fn scroll(&mut self, notches: i32) -> Result<()> {
        let point = self.pointer()?;
        self.on_target(point, "move the pointer into the window first")?;
        self.sent(&[Event::Wheel(notches)])
    }

    /// Waits `ms` while everything held stays checked.
    fn hold(&mut self, ms: u32) -> Result<()> {
        let until = self.deck.now() + Duration::from_millis(u64::from(ms));
        loop {
            self.aimed()?;
            let now = self.deck.now();
            if now >= until {
                return Ok(());
            }
            self.deck
                .sleep((until - now).min(Duration::from_millis(u64::from(TICK))));
        }
    }

    /// Holds the button while moving from `at` to `to` in a straight line, and
    /// arrives there before the button comes up.
    fn sliding(&mut self, at: (i32, i32), to: Option<(i32, i32)>, ms: u32) -> Result<()> {
        let Some(to) = to else {
            return self.hold(ms);
        };
        let start = self.deck.now();
        let span = Duration::from_millis(u64::from(ms));
        let mut here = at;
        loop {
            self.aimed()?;
            let elapsed = self.deck.now().saturating_duration_since(start);
            if elapsed >= span {
                break;
            }
            let wanted = along(at, to, elapsed, span);
            if wanted != here {
                self.sent(&[Event::To(wanted)])?;
                here = wanted;
            }
            self.deck
                .sleep((span - elapsed).min(Duration::from_millis(u64::from(TICK))));
        }
        // However the wait ended — a short hold, a tick that came early — the
        // pointer is sent to the end of the drag before the button is released,
        // so the release lands where the step said.
        if here != to {
            self.sent(&[Event::To(to)])?;
        }
        Ok(())
    }

    fn pointer(&self) -> Result<(i32, i32)> {
        self.deck
            .pointer()
            .ok_or_else(|| self.stop("the pointer position is unreadable"))
    }
}

/// The point `part` of the way from `from` to `to`.
fn along(from: (i32, i32), to: (i32, i32), part: Duration, whole: Duration) -> (i32, i32) {
    let share = part.as_secs_f64() / whole.as_secs_f64();
    let reach = |from: i32, to: i32| {
        let span = f64::from(to - from);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the line stays between two screen points"
        )]
        let moved = (share * span).round() as i32;
        from + moved
    };
    (reach(from.0, to.0), reach(from.1, to.1))
}

/// The window Windows knows by this number.
fn hwnd(window: u64) -> HWND {
    HWND(window as usize as *mut _)
}

/// The number Windows knows this window by.
fn number(window: HWND) -> u64 {
    window.0 as usize as u64
}

/// Whether `pid` runs with administrator rights. A process this desktop cannot
/// ask about counts as elevated, so the call is refused instead of dropped.
fn elevated(pid: u32) -> bool {
    let Ok(process) = (unsafe {
        // SAFETY: the pid is passed by value and the returned handle is closed here.
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    }) else {
        return true;
    };
    // SAFETY: the handle came from OpenProcess and is owned here alone.
    let process = unsafe { ::windows::core::Owned::new(process) };
    let mut token = ::windows::Win32::Foundation::HANDLE::default();
    // SAFETY: `process` is a live process handle and `token` is a live output buffer.
    if unsafe { OpenProcessToken(*process, TOKEN_QUERY, &mut token) }.is_err() {
        return true;
    }
    // SAFETY: the token came from OpenProcessToken and belongs to this call.
    let token = unsafe { ::windows::core::Owned::new(token) };
    let mut level = TOKEN_ELEVATION::default();
    let mut written = 0;
    // SAFETY: `level` is a live TOKEN_ELEVATION and its size is passed with it.
    let asked = unsafe {
        GetTokenInformation(
            *token,
            TokenElevation,
            Some(std::ptr::from_mut(&mut level).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        )
    };
    asked.is_ok() && level.TokenIsElevated != 0
}

/// The real desktop.
struct Screen;

impl Screen {
    fn new() -> Result<Self> {
        crate::windows::unlocked()?;
        Ok(Self)
    }
}

impl Deck for Screen {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }

    fn front(&self) -> Option<u64> {
        // SAFETY: reads the foreground window; nothing is dereferenced here.
        let window = unsafe { GetForegroundWindow() };
        if window.is_invalid() {
            return None;
        }
        // A window another process minimised can stay the one Windows calls the
        // foreground window when nothing else can be activated. Nobody sees it,
        // so it is not in front: a call stops instead of typing into it, and
        // `front: true` restores it instead of passing for a window in front.
        // SAFETY: reads the minimised bit of the window just returned.
        if unsafe { IsIconic(window) }.as_bool() {
            return None;
        }
        Some(number(window))
    }

    fn root_at(&self, (x, y): (i32, i32)) -> Option<u64> {
        // SAFETY: the point is passed by value, in physical screen pixels.
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        if hit.is_invalid() {
            return None;
        }
        // SAFETY: Windows validates the handle it just returned.
        let root = unsafe { GetAncestor(hit, GA_ROOT) };
        (!root.is_invalid()).then(|| number(root))
    }

    fn pointer(&self) -> Option<(i32, i32)> {
        crate::windows::cursor_position()
    }

    fn target(&self, window: u64, pid: u32) -> Result<()> {
        let window = hwnd(window);
        // SAFETY: Windows validates the handle itself.
        let live = unsafe { IsWindow(Some(window)) }.as_bool();
        ensure!(live, "no such window");
        // SAFETY: reads the visibility bit of a live window.
        let shown = unsafe { IsWindowVisible(window) }.as_bool();
        ensure!(shown, "the window is not on screen");
        // SAFETY: Windows validates the handle and finds its root.
        let root = unsafe { GetAncestor(window, GA_ROOT) };
        ensure!(
            root == window,
            "ene plays a top-level window, not a part of one"
        );
        let mut owner = 0;
        // SAFETY: the window is live and `owner` is a live output buffer.
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        ensure!(
            owner == pid,
            "that window belongs to process {owner}, not to {pid}"
        );
        crate::windows::ensure_not_self_window(window)?;
        ensure!(!elevated(pid) || elevated(std::process::id()), ELEVATED);
        Ok(())
    }

    fn raise(&mut self, window: u64) -> Result<()> {
        let target = hwnd(window);
        // SAFETY: reads the minimised bit of a live window.
        if unsafe { IsIconic(target) }.as_bool() {
            // SAFETY: only the show state of a live window changes.
            let _restored = unsafe { ShowWindow(target, SW_RESTORE) };
        }
        // SAFETY: only the front window changes.
        if unsafe { SetForegroundWindow(target) }.as_bool() {
            return Ok(());
        }
        // Windows only lets the thread that owns the front hand it over. The
        // usual way round that: a key event for a key that does nothing, and the
        // input queue of the window's thread attached while the front is asked
        // for. The caller waits to see whether it worked.
        // SAFETY: the window is live, so its thread id is readable.
        let owner = unsafe { GetWindowThreadProcessId(target, None) };
        // SAFETY: reads the calling thread, which is this one.
        let mine = unsafe { GetCurrentThreadId() };
        // SAFETY: attaches two live threads; detached again below.
        let attached = owner != 0
            && owner != mine
            && unsafe { AttachThreadInput(mine, owner, true) }.as_bool();
        let spare = Key(SPARE);
        let _nudge = self.send(&[Event::Key(spare, true), Event::Key(spare, false)]);
        // SAFETY: only the front window changes.
        let _fronted = unsafe { SetForegroundWindow(target) };
        if attached {
            // SAFETY: detaches the two threads attached above.
            let _detached = unsafe { AttachThreadInput(mine, owner, false) };
        }
        Ok(())
    }

    fn view(&self, window: u64) -> Result<View> {
        let target = hwnd(window);
        let mut client = RECT::default();
        // SAFETY: the window is live and `client` is a live output rectangle.
        unsafe { GetClientRect(target, &mut client) }?;
        let mut corner = POINT::default();
        // SAFETY: the window is live and `corner` is a live point.
        let placed = unsafe { ClientToScreen(target, &mut corner) }.as_bool();
        ensure!(placed, "cannot place the window on the screen");
        let area = Rect {
            x: corner.x,
            y: corner.y,
            width: client.right.abs_diff(client.left),
            height: client.bottom.abs_diff(client.top),
        };
        ensure!(
            area.width > 0 && area.height > 0,
            "the window has no client area to show"
        );
        let bounds = RECT {
            left: area.x,
            top: area.y,
            right: area.right(),
            bottom: area.bottom(),
        };
        // SAFETY: `bounds` is a live rectangle of the virtual screen.
        let monitor = unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST) };
        let info = crate::windows::monitor_info(monitor)
            .context("the monitor of that window is unavailable")?;
        let held = info.rcMonitor;
        let monitor = Rect {
            x: held.left,
            y: held.top,
            width: held.right.abs_diff(held.left),
            height: held.bottom.abs_diff(held.top),
        };
        let shown = overlap(area, monitor);
        ensure!(
            shown.width > 0 && shown.height > 0,
            "the window is not on a monitor"
        );
        Ok(View {
            client: area,
            shown,
        })
    }

    fn grab(&mut self, region: Rect) -> Result<RgbImage> {
        // A whole monitor is captured and then cropped: a part of one is not
        // something this desktop offers.
        // SAFETY: the corner of the region is passed by value.
        let monitor = unsafe {
            MonitorFromPoint(
                POINT {
                    x: region.x,
                    y: region.y,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        };
        let info = crate::windows::monitor_info(monitor)
            .context("the monitor of that window is unavailable")?;
        let held = info.rcMonitor;
        let whole = crate::computer::Bounds {
            x: held.left,
            y: held.top,
            width: held.right.abs_diff(held.left),
            height: held.bottom.abs_diff(held.top),
        };
        ensure!(
            region.x >= whole.x
                && region.y >= whole.y
                && region.right() <= whole.x.saturating_add_unsigned(whole.width)
                && region.bottom() <= whole.y.saturating_add_unsigned(whole.height),
            "the window moved while it was read: look again"
        );
        let pixels = crate::computer::capture(whole)?;
        let left = u32::try_from(region.x - whole.x).unwrap_or(0);
        let top = u32::try_from(region.y - whole.y).unwrap_or(0);
        Ok(image::imageops::crop_imm(&pixels, left, top, region.width, region.height).to_image())
    }

    fn send(&mut self, events: &[Event]) -> Result<()> {
        let mut inputs: Vec<INPUT> = Vec::with_capacity(events.len());
        for event in events {
            match *event {
                Event::To((x, y)) => {
                    // SAFETY: the point is passed by value, in physical screen pixels.
                    let moved = unsafe { SetCursorPos(x, y) }.is_ok();
                    ensure!(moved, "the pointer did not move to {x},{y}");
                }
                Event::Key(key, down) => inputs.push(key.press(down)?),
                Event::Button(button, down) => {
                    inputs.push(mouse(button.flags(down), 0, 0, 0));
                }
                Event::By((dx, dy)) => inputs.push(mouse(MOUSEEVENTF_MOVE, dx, dy, 0)),
                Event::Wheel(notches) => {
                    #[expect(
                        clippy::cast_sign_loss,
                        reason = "Windows reads the wheel as a signed value in an unsigned field"
                    )]
                    let data = notches.saturating_mul(NOTCH) as u32;
                    inputs.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, data));
                }
            }
        }
        if inputs.is_empty() {
            return Ok(());
        }
        // SAFETY: `inputs` is a live, fully initialised slice, and the size of
        // one element is passed with it.
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        ensure!(
            sent as usize == inputs.len(),
            "Windows took {sent} of {} input events",
            inputs.len()
        );
        Ok(())
    }
}

impl Key {
    /// The input Windows takes for this key, as a scan code, since that is what
    /// a game reads.
    ///
    /// The spare key has no scan code at all, because Windows assigns it to
    /// nothing; it is the nudge that takes the front, and it goes by virtual key.
    fn press(self, down: bool) -> Result<INPUT> {
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        if self.0 == SPARE {
            return Ok(key_input(VIRTUAL_KEY(self.0), 0, flags));
        }
        // SAFETY: maps a virtual-key code to its scan code; no memory is passed.
        let scan = unsafe { MapVirtualKeyW(u32::from(self.0), MAPVK_VK_TO_VSC) };
        ensure!(scan != 0, "Windows knows no scan code for this key");
        flags |= KEYEVENTF_SCANCODE;
        if self.extended() {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        Ok(key_input(
            VIRTUAL_KEY(0),
            u16::try_from(scan).unwrap_or_default(),
            flags,
        ))
    }
}

/// One key input: a scan code is what a game reads, and `wVk` stays empty for
/// it; with no scan code the key is named instead.
fn key_input(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

impl Button {
    fn flags(self, down: bool) -> MOUSE_EVENT_FLAGS {
        match (self, down) {
            (Self::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (Self::Left, false) => MOUSEEVENTF_LEFTUP,
            (Self::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (Self::Right, false) => MOUSEEVENTF_RIGHTUP,
            (Self::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (Self::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        }
    }
}

/// One mouse input: a move, a button or a wheel turn.
fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    const WINDOW: u64 = 0x1234;
    const OTHER: u64 = 0x5678;
    const PID: u32 = 4321;

    /// What the call is told about the desktop, and what the fake changes while
    /// the call runs.
    #[derive(Default)]
    struct Shared {
        stopped: Cell<bool>,
        asked: Cell<bool>,
        owns: Cell<bool>,
    }

    /// A desktop that records what it was asked to do, with a clock the waits
    /// move instead of the real one.
    struct Fake {
        shared: Rc<Shared>,
        clock: Cell<Instant>,
        front: Cell<Option<u64>>,
        root: Cell<Option<u64>>,
        pointer: Cell<(i32, i32)>,
        client: Rect,
        events: RefCell<Vec<Event>>,
        /// What the desktop does once this many events were sent.
        lose_front_at: Cell<Option<usize>>,
        ask_at: Cell<Option<usize>>,
        stop_at: Cell<Option<usize>>,
        /// Faults in the middle of a batch, like a driver that falls over.
        panic_at: Cell<Option<usize>>,
        /// Hands the front to another window on a wait of exactly this long.
        lose_front_on_sleep: Cell<Option<Duration>>,
        /// Hands the front to another window while the picture is taken.
        lose_front_on_grab: Cell<bool>,
        /// How often the screen was captured.
        grabs: Cell<u32>,
        /// Moves the window to this client origin before the call runs.
        moved_to: Cell<Option<i32>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                shared: Rc::default(),
                clock: Cell::new(Instant::now()),
                front: Cell::new(Some(WINDOW)),
                root: Cell::new(Some(WINDOW)),
                pointer: Cell::new((300, 300)),
                client: Rect {
                    x: 100,
                    y: 50,
                    width: 800,
                    height: 600,
                },
                events: RefCell::new(Vec::new()),
                lose_front_at: Cell::new(None),
                ask_at: Cell::new(None),
                stop_at: Cell::new(None),
                panic_at: Cell::new(None),
                lose_front_on_sleep: Cell::new(None),
                lose_front_on_grab: Cell::new(false),
                grabs: Cell::new(0),
                moved_to: Cell::new(None),
            }
        }

        fn sent(&self) -> Vec<Event> {
            self.events.borrow().clone()
        }

        /// The picture this fake's last call returned for the window where it
        /// was then.
        fn picture(&self, size: (u32, u32)) -> Picture {
            Picture {
                client: (self.client.width, self.client.height),
                clip: (0, 0),
                shown: (self.client.width, self.client.height),
                size,
            }
        }

        /// Plays one call with the rules this fake tells the desktop about.
        fn play(&mut self, request: &Request, seen: Option<Picture>) -> Result<Played> {
            let shared = self.shared.clone();
            let stopped = || shared.stopped.get();
            let asked = || shared.asked.get();
            let owner = shared.clone();
            let owns = move |pid: u32| pid == PID && owner.owns.get();
            let rules = Rules {
                stopped: &stopped,
                asked: &asked,
                owns: &owns,
            };
            drive(self, request, seen, &rules)
        }
    }

    impl Deck for Fake {
        fn now(&self) -> Instant {
            self.clock.get()
        }

        fn sleep(&mut self, wait: Duration) {
            self.clock.set(self.clock.get() + wait);
            if self.lose_front_on_sleep.get() == Some(wait) {
                self.front.set(Some(OTHER));
            }
        }

        fn front(&self) -> Option<u64> {
            self.front.get()
        }

        fn root_at(&self, _: (i32, i32)) -> Option<u64> {
            self.root.get()
        }

        fn pointer(&self) -> Option<(i32, i32)> {
            Some(self.pointer.get())
        }

        fn target(&self, _: u64, _: u32) -> Result<()> {
            Ok(())
        }

        fn raise(&mut self, window: u64) -> Result<()> {
            self.front.set(Some(window));
            Ok(())
        }

        fn view(&self, _: u64) -> Result<View> {
            let client = Rect {
                x: self.moved_to.get().unwrap_or(self.client.x),
                ..self.client
            };
            Ok(View {
                client,
                shown: client,
            })
        }

        fn grab(&mut self, region: Rect) -> Result<RgbImage> {
            self.grabs.set(self.grabs.get() + 1);
            if self.lose_front_on_grab.get() {
                self.front.set(Some(OTHER));
            }
            Ok(RgbImage::new(region.width, region.height))
        }

        fn send(&mut self, events: &[Event]) -> Result<()> {
            let mut sent = self.events.borrow_mut();
            for event in events {
                sent.push(*event);
                let count = sent.len();
                if self.panic_at.get() == Some(count) {
                    panic!("the desktop fell over");
                }
                if self.lose_front_at.get() == Some(count) {
                    self.front.set(Some(OTHER));
                }
                if self.ask_at.get() == Some(count) {
                    self.shared.asked.set(true);
                }
                if self.stop_at.get() == Some(count) {
                    self.shared.stopped.set(true);
                }
            }
            Ok(())
        }
    }

    fn request(steps: Vec<Step>) -> Request {
        Request::new(PID, WINDOW, false, steps).expect("a call this desktop may run")
    }

    fn key(name: &str) -> Key {
        Key::parse(name).expect("a key this desktop presses")
    }

    fn keys(names: &[&str], ms: u32) -> Step {
        Step::Keys {
            keys: names.iter().map(|name| key(name)).collect(),
            ms,
        }
    }

    /// A held key comes up again, after being held for as long as it says.
    #[test]
    fn a_held_key_is_pressed_and_let_go() {
        let mut fake = Fake::new();
        let started = fake.now();
        fake.play(&request(vec![keys(&["w", "shift"], 100)]), None)
            .expect("a play this desktop may run");
        assert_eq!(
            fake.sent(),
            vec![
                Event::Key(key("w"), true),
                Event::Key(key("shift"), true),
                Event::Key(key("shift"), false),
                Event::Key(key("w"), false),
            ]
        );
        assert!(fake.now() - started >= Duration::from_millis(100));
    }

    /// The user taking the front away stops the call, lets go of what it held,
    /// and says how far it got.
    #[test]
    fn losing_the_front_lets_go_and_says_how_far_it_got() {
        let mut fake = Fake::new();
        // The key goes down, and the user switches away right after.
        fake.lose_front_at.set(Some(1));
        let error = fake
            .play(&request(vec![keys(&["w"], 500)]), None)
            .expect_err("it stopped");
        let said = error.to_string();
        assert!(
            said.contains("stopped in step 1 of 1, which may have run in part"),
            "{said}"
        );
        assert!(said.contains("switched away"), "{said}");
        assert!(said.contains("front: true"), "{said}");
        assert_eq!(
            fake.sent(),
            vec![Event::Key(key("w"), true), Event::Key(key("w"), false)]
        );
    }

    /// A card or the settings waiting for the user stops the call the same way.
    #[test]
    fn a_waiting_user_stops_the_call() {
        let mut fake = Fake::new();
        fake.ask_at.set(Some(1));
        let error = fake
            .play(&request(vec![keys(&["w"], 500)]), None)
            .expect_err("it stopped");
        assert!(error.to_string().contains("answering"), "{error}");
        assert_eq!(
            fake.sent(),
            vec![Event::Key(key("w"), true), Event::Key(key("w"), false)]
        );
    }

    /// A cancelled run stops and lets go of what it held.
    #[test]
    fn a_cancelled_run_lets_go() {
        let mut fake = Fake::new();
        fake.stop_at.set(Some(1));
        let error = fake
            .play(&request(vec![keys(&["space"], 1_000)]), None)
            .expect_err("it stopped");
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(
            fake.sent(),
            vec![
                Event::Key(key("space"), true),
                Event::Key(key("space"), false)
            ]
        );
    }

    /// A click never goes down while another window is under the pointer.
    #[test]
    fn another_window_under_the_pointer_gets_no_button() {
        let mut fake = Fake::new();
        fake.root.set(Some(OTHER));
        let picture = fake.picture((800, 600));
        let step = Step::Click {
            at: (10, 10),
            button: Button::Left,
            ms: 0,
            to: None,
        };
        let error = fake
            .play(&request(vec![step]), Some(picture))
            .expect_err("it stopped");
        assert!(error.to_string().contains("another window"), "{error}");
        assert!(
            !fake
                .sent()
                .iter()
                .any(|event| matches!(event, Event::Button(..))),
            "{:?}",
            fake.sent()
        );
    }

    /// Without `front: true` nothing is sent to a window that is not in front,
    /// and with it the window comes forward and the call runs.
    #[test]
    fn a_window_that_is_not_in_front_is_left_alone() {
        let mut fake = Fake::new();
        fake.front.set(Some(OTHER));
        let error = fake
            .play(&request(vec![keys(&["w"], 0)]), None)
            .expect_err("it stopped");
        assert!(error.to_string().contains("not in front"), "{error}");
        assert_eq!(fake.sent(), Vec::new(), "nothing was sent");

        let asked = Request::new(PID, WINDOW, true, vec![keys(&["w"], 0)]).expect("a call");
        fake.play(&asked, None).expect("a call that fronts");
        assert_eq!(fake.front.get(), Some(WINDOW));
        assert_eq!(
            fake.sent(),
            vec![Event::Key(key("w"), true), Event::Key(key("w"), false)]
        );
    }

    /// A coordinate is only usable with the picture it was read from, and only
    /// while the client area is still the size that picture showed.
    #[test]
    fn coordinates_need_the_picture_they_were_read_from() {
        let mut fake = Fake::new();
        let moving = request(vec![Step::Move { to: (1, 1) }]);
        let error = fake
            .play(&moving, None)
            .expect_err("there is no picture yet");
        assert!(error.to_string().contains("look first"), "{error}");

        let resized = Picture {
            client: (801, 600),
            ..fake.picture((800, 600))
        };
        let error = fake
            .play(&moving, Some(resized))
            .expect_err("the window changed size");
        assert!(error.to_string().contains("look first"), "{error}");

        let outside = Step::Move { to: (800, 0) };
        let error = fake
            .play(&request(vec![outside]), Some(fake.picture((800, 600))))
            .expect_err("x,y is outside the picture");
        assert!(error.to_string().contains("outside the picture"), "{error}");
        assert_eq!(fake.sent(), Vec::new(), "nothing was sent");
    }

    /// A picture of part of the client area maps back to the right place in the
    /// client area, through the scale the picture was encoded at.
    #[test]
    fn picture_pixels_map_through_scale_and_clip() {
        // A 1000x900 part of a client area, starting 10 by 20 in, encoded 1280
        // pixels wide.
        let picture = Picture {
            client: (1600, 900),
            clip: (10, 20),
            shown: (1000, 900),
            size: (1280, 1152),
        };
        assert_eq!(picture.client_point(0, 0), Some((10, 20)));
        // 1280 picture pixels are 1000 client pixels, so 640 are 500.
        assert_eq!(picture.client_point(640, 576), Some((510, 470)));
        // The last pixel is still inside the picture.
        assert!(picture.client_point(1279, 1151).is_some());
        assert_eq!(picture.client_point(1280, 0), None);
        assert_eq!(picture.client_point(0, 1152), None);
        assert_eq!(picture.client_point(-1, 0), None);
    }

    /// A window dragged somewhere else without being resized still aims where
    /// it is now: the picture remembers nothing about where the window was.
    #[test]
    fn a_window_moved_without_resizing_aims_at_where_it_is_now() {
        let mut fake = Fake::new();
        let picture = fake.picture((800, 600));
        // It is dragged 100 pixels to the right, at the same size.
        fake.moved_to.set(Some(200));
        fake.play(&request(vec![Step::Move { to: (0, 0) }]), Some(picture))
            .expect("a play this desktop may run");
        assert_eq!(fake.sent(), vec![Event::To((200, 50))]);
    }

    /// A drag ends where the step said, before the button comes up, however
    /// short the hold is.
    #[test]
    fn a_drag_arrives_before_the_button_comes_up() {
        for ms in [0, 100] {
            let mut fake = Fake::new();
            let picture = fake.picture((800, 600));
            let step = Step::Click {
                at: (0, 0),
                button: Button::Left,
                ms,
                to: Some((10, 10)),
            };
            fake.play(&request(vec![step]), Some(picture))
                .expect("a play this desktop may run");
            let sent = fake.sent();
            let end = sent.len();
            // The picture's (10, 10) is the client area's, at (100, 50) on the
            // screen in this fake.
            assert_eq!(
                sent[end - 2],
                Event::To((110, 60)),
                "the drag reached its end before the button came up ({ms} ms): {sent:?}"
            );
            assert_eq!(sent[end - 1], Event::Button(Button::Left, false));
        }
    }

    /// Keys go to the window in front, so a game is played with the pointer
    /// resting over another window.
    #[test]
    fn keys_go_to_the_window_in_front_not_under_the_pointer() {
        let mut fake = Fake::new();
        fake.root.set(Some(OTHER));
        fake.play(&request(vec![keys(&["w"], 0)]), None)
            .expect("keys reach the window in front");
        assert_eq!(
            fake.sent(),
            vec![Event::Key(key("w"), true), Event::Key(key("w"), false)]
        );
    }

    /// The wheel turns the window under the pointer, so it is refused — with
    /// what to do about it — while the pointer rests over another one.
    #[test]
    fn a_wheel_turns_only_over_the_window() {
        let mut fake = Fake::new();
        fake.root.set(Some(OTHER));
        let error = fake
            .play(&request(vec![Step::Scroll { notches: 2 }]), None)
            .expect_err("it stopped");
        let said = error.to_string();
        assert!(
            said.contains("move the pointer into the window first"),
            "{said}"
        );
        assert_eq!(fake.sent(), Vec::new(), "nothing was sent");
    }

    /// Switching away before the picture is taken refuses the picture: it would
    /// be somebody else's screen on its way to the model.
    #[test]
    fn switching_away_before_the_picture_is_refused() {
        let mut fake = Fake::new();
        fake.lose_front_on_sleep
            .set(Some(Duration::from_millis(u64::from(AFTER))));
        let error = fake
            .play(&request(Vec::new()), None)
            .expect_err("it stopped");
        let said = error.to_string();
        assert!(said.contains("switched away"), "{said}");
        // Nothing was sent, so the reason is the whole answer.
        assert!(!said.contains("steps ran"), "{said}");
        assert_eq!(fake.grabs.get(), 0, "the screen was not captured at all");
    }

    /// A call whose steps did run says so when the picture is missing, so the
    /// model does not tell the user that nothing was pressed.
    #[test]
    fn every_step_ran_but_the_picture_is_missing() {
        let mut fake = Fake::new();
        fake.lose_front_on_sleep
            .set(Some(Duration::from_millis(u64::from(AFTER))));
        let error = fake
            .play(&request(vec![keys(&["w"], 0), keys(&["space"], 0)]), None)
            .expect_err("it stopped");
        let said = error.to_string();
        assert!(
            said.starts_with("all 2 steps ran, but there is no picture of the result: "),
            "{said}"
        );
        assert!(said.contains("switched away"), "{said}");
        assert_eq!(
            fake.sent(),
            vec![
                Event::Key(key("w"), true),
                Event::Key(key("w"), false),
                Event::Key(key("space"), true),
                Event::Key(key("space"), false)
            ],
            "the steps were played"
        );
    }

    /// The same while the picture is taken: the pixels are dropped instead of
    /// being sent to the model.
    #[test]
    fn switching_away_while_the_picture_is_taken_is_refused() {
        let mut fake = Fake::new();
        fake.lose_front_on_grab.set(true);
        let error = fake
            .play(&request(Vec::new()), None)
            .expect_err("it stopped");
        assert!(error.to_string().contains("switched away"), "{error}");
    }

    /// A call that was stopped takes nothing from the user's screen: not the
    /// front, and not the window's input.
    #[test]
    fn a_cancelled_call_does_not_take_the_front() {
        let mut fake = Fake::new();
        fake.front.set(Some(OTHER));
        fake.shared.stopped.set(true);
        let fronted = Request::new(PID, WINDOW, true, vec![keys(&["w"], 0)]).expect("a call");
        let error = fake.play(&fronted, None).expect_err("it stopped");
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(fake.front.get(), Some(OTHER), "the front was left alone");
        assert_eq!(fake.sent(), Vec::new(), "nothing was sent");
    }

    /// The nudge that receives the front goes by virtual key: Windows assigns
    /// that key no scan code at all.
    #[test]
    fn the_spare_key_goes_by_virtual_key() {
        let input = Key(SPARE).press(true).expect("the nudge is sent");
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        // SAFETY: the input was built as a key event just above, so the union
        // holds a `KEYBDINPUT`.
        let key = unsafe { input.Anonymous.ki };
        assert_eq!(key.wVk, VIRTUAL_KEY(SPARE));
        assert_eq!(key.wScan, 0);
        assert_eq!(key.dwFlags, KEYBD_EVENT_FLAGS(0));
    }

    /// The limits are checked before anything is sent.
    #[test]
    fn limits_are_refused_before_any_input() {
        let wait = |ms| Step::Wait { ms };
        let too_many: Vec<Step> = (0..=STEPS).map(|_| wait(0)).collect();
        assert!(Request::new(PID, WINDOW, false, too_many).is_err());
        assert!(Request::new(PID, WINDOW, false, vec![wait(LONGEST + 1)]).is_err());
        let long: Vec<Step> = (0..3).map(|_| wait(4_000)).collect();
        let error = Request::new(PID, WINDOW, false, long).expect_err("too long together");
        assert!(error.to_string().contains("together"), "{error}");
        // The most one call may hold is still allowed.
        let most: Vec<Step> = (0..2).map(|_| wait(LONGEST)).collect();
        assert!(Request::new(PID, WINDOW, false, most).is_ok());
    }

    /// The Windows key and the combinations that leave the window are refused.
    #[test]
    fn keys_that_leave_the_window_are_refused() {
        for name in ["win", "lwin", "meta", "cmd", "nonsense", ""] {
            assert!(Key::parse(name).is_err(), "{name}");
        }
        for names in [
            vec!["alt", "tab"],
            vec!["alt", "escape"],
            vec!["ctrl", "escape"],
            vec!["ctrl", "shift", "escape"],
        ] {
            assert!(
                Request::new(PID, WINDOW, false, vec![keys(&names, 0)]).is_err(),
                "{names:?}"
            );
        }
        // The keys a window does use are all there.
        for name in [
            "w", "7", "space", "enter", "f12", "shift", "ctrl", "alt", ",", "-",
        ] {
            assert!(Key::parse(name).is_ok(), "{name}");
        }
    }

    /// ene and its own processes are refused before the window is looked at.
    #[test]
    fn ene_itself_is_refused() {
        let mut fake = Fake::new();
        fake.shared.owns.set(true);
        let error = fake
            .play(&request(vec![Step::Wait { ms: 0 }]), None)
            .expect_err("it stopped");
        assert!(error.to_string().contains("off limits"), "{error}");
        assert_eq!(fake.sent(), Vec::new(), "nothing was sent");
    }

    /// A fault while a key is held still lets go of it.
    #[test]
    fn a_fault_still_lets_go() {
        let mut fake = Fake::new();
        // The key goes down, then the desktop falls over.
        fake.panic_at.set(Some(1));
        let request = request(vec![keys(&["w"], 500)]);
        let faulted =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fake.play(&request, None)));
        assert!(faulted.is_err(), "the fault reached the caller");
        assert_eq!(
            fake.sent(),
            vec![Event::Key(key("w"), true), Event::Key(key("w"), false)]
        );
    }

    /// A whole call comes back with a picture of the client area, and counts
    /// what it ran.
    #[test]
    fn a_call_comes_back_with_a_picture() {
        let mut fake = Fake::new();
        let request = request(vec![
            Step::Click {
                at: (0, 0),
                button: Button::Right,
                ms: 0,
                to: Some((10, 10)),
            },
            Step::Scroll { notches: -2 },
        ]);
        let picture = fake.picture((800, 600));
        let played = fake.play(&request, Some(picture)).expect("a played call");
        assert_eq!(played.steps, 2);
        assert_eq!(played.picture.client, (800, 600));
        assert_eq!(played.picture.size, (800, 600));
        assert_eq!(played.picture.client_point(0, 0), Some((0, 0)));
        assert!(matches!(fake.sent().last(), Some(Event::Wheel(-2))));
    }
}
