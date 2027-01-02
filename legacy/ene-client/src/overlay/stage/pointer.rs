//! What the pointer does to the characters: a click, carrying one, the menu and
//! files dropped on one.

use super::{Place, Role, Stage};
use crate::{
    desktop::Action,
    overlay::{Gesture, TouchRegion},
};
use glam::Vec2;
use std::path::PathBuf;

/// How far the pointer moves, in logical pixels, before a click is a drag.
const DRAG: f32 = 4.;
/// How far around its head bone a character feels a pat, in metres.
const HEAD: f32 = 0.11;

pub(in crate::overlay) enum Input {
    Move,
    Press,
    Release,
    MenuPress,
    MenuRelease,
    Files(Vec<PathBuf>),
}

/// The characters the buttons are down on.
#[derive(Default)]
pub(super) struct Pointer {
    held: Option<Held>,
    menu: Option<String>,
}

/// The character the main button is down on.
struct Held {
    character: String,
    /// Where on the desktop it was pressed.
    start: Vec2,
    /// From there to its feet, in logical pixels.
    feet: Vec2,
    /// Whether the pointer moved far enough to carry it.
    carried: bool,
}

impl Pointer {
    pub(super) fn carries(&self, character: &str) -> bool {
        let held = self.held.as_ref();
        held.is_some_and(|held| held.carried && held.character == character)
    }
}

impl Stage {
    /// Whether the main button is down on a character.
    pub(in crate::overlay) fn holds(&self) -> bool {
        self.pointer.held.is_some()
    }

    /// Whether a window must take the pointer when it is at `at` on `output`.
    #[cfg(any(windows, test))]
    pub(in crate::overlay) fn touchable(&self, output: &str, at: Vec2) -> bool {
        self.holds() || self.target(output, at).is_some()
    }

    /// The front character at `at` on `output`.
    fn target(&self, output: &str, at: Vec2) -> Option<String> {
        let regions = self.regions(self.output(output)?);
        let touched = regions.filter(|(_, region)| region.contains(at));
        touched.last().map(|(id, _)| id.to_owned())
    }

    /// Takes in what the pointer did at `at`, in logical pixels of `output`.
    pub(in crate::overlay) fn input(&mut self, output: &str, at: Vec2, input: Input) {
        let Some(screen) = self.output(output) else {
            return self.let_go();
        };
        let (point, unit) = (screen.desktop_position(at), screen.units_per_logical_pixel);
        let target = self.target(output, at);
        match input {
            Input::Press => {
                self.pointer.held = target.and_then(|character| {
                    let origin = self.actor(&character)?.character.placement?.origin;
                    Some(Held {
                        character,
                        start: point,
                        feet: (origin - point) / unit,
                        carried: false,
                    })
                });
            }
            Input::Move => self.carry(output, point, unit),
            Input::Release => {
                self.carry(output, point, unit);
                let held = self.pointer.held.take_if(|held| !held.carried);
                match held {
                    Some(held) => self.click(&held.character, point),
                    None => self.let_go(),
                }
            }
            Input::MenuPress => self.pointer.menu = target,
            Input::MenuRelease => {
                let pressed = self.pointer.menu.take();
                if let Some(character) = pressed
                    && target.as_ref() == Some(&character)
                {
                    self.backstage.audience.ask(Action::Menu(character));
                }
            }
            Input::Files(paths) => {
                if let Some(character) = target {
                    self.react(&character, Role::Tap);
                    let attach = Action::Attach { character, paths };
                    self.backstage.audience.ask(attach);
                }
            }
        }
    }

    /// Moves the character the pointer holds, which may be on another output by
    /// now.
    fn carry(&mut self, output: &str, point: Vec2, unit: f32) {
        let Some(held) = &mut self.pointer.held else {
            return;
        };
        let mut actors = self.actors.iter_mut();
        let Some(actor) = actors.find(|actor| actor.character.id == held.character) else {
            return self.let_go();
        };
        if !held.carried {
            if point.distance(held.start) <= DRAG * unit {
                return;
            }
            held.carried = true;
            actor.rise();
            let audience = &self.backstage.audience;
            audience.touched(&held.character, Gesture::Drag(true));
        }
        let mut outputs = self.outputs.iter();
        let under = outputs.clone().find(|o| o.bounds().contains(point));
        if let Some(under) = under.or_else(|| outputs.find(|o| o.name == output)) {
            actor.character.place = Place {
                output: Some(under.name.clone()),
                position: Some((under.logical_position(point) + held.feet).to_array()),
            };
        }
    }

    /// Puts down whatever the pointer holds, as when it is taken away.
    pub(in crate::overlay) fn let_go(&mut self) {
        self.pointer.menu = None;
        if let Some(held) = self.pointer.held.take_if(|held| held.carried) {
            let audience = &self.backstage.audience;
            audience.touched(&held.character, Gesture::Drag(false));
            self.settled(&held.character);
        }
        self.pointer.held = None;
    }

    fn click(&mut self, character: &str, point: Vec2) {
        let Some(actor) = self.actor(character) else {
            return;
        };
        let (head, placement) = (actor.character.head(), actor.character.placement);
        let on_head = head
            .zip(placement)
            .is_some_and(|(head, placement)| point.distance(head) <= HEAD * placement.scale);
        let (region, reaction) = if on_head {
            (TouchRegion::Head, Role::HeadPat)
        } else {
            (TouchRegion::Body, Role::Tap)
        };
        let audience = &self.backstage.audience;
        audience.touched(character, Gesture::Click(region));
        audience.ask(Action::Select(character.to_owned()));
        self.react(character, reaction);
    }

    /// Has a character answer a touch, unless it is in the middle of a gesture.
    fn react(&mut self, character: &str, role: Role) {
        let reaction = self.backstage.motions.role(role).cloned();
        if let Some(mut motion) = reaction
            && let Some(actor) = self.actor(character)
            && actor.gesture.is_none()
        {
            motion.looping = false;
            actor.play(motion);
        }
    }
}
