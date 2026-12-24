//! The characters of one scene, on the thread that draws them.
//!
//! Each plays what matters most now: being carried, then a gesture, then what
//! it is busy with, then how it rests.

mod perch;
mod pointer;

pub(super) use pointer::Input;

use super::{Backstage, Cue, Cued, Heads, Look};
use crate::{
    desktop::Action,
    motions::{Catalog, Role},
};
use anyhow::{Context as _, Result, ensure};
use ene_vrm_wgpu::{
    Motion, Output, Place, Placement, Rect,
    character::{Character, Loader, State},
    gpu::Graphics,
};
use glam::Vec2;
use perch::Seat;
use pointer::Pointer;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// The expression that is no expression.
const NEUTRAL: &str = "neutral";
/// How far a head moves, in pixels, before the desktop hears of it.
const HEAD_STEP: u32 = 8;

pub(super) struct Stage {
    backstage: Backstage,
    loader: Loader,
    /// What characters stand on, which the windows keep up to date.
    pub outputs: Vec<Output>,
    /// Whether the desktop, and with it every character, is out of sight.
    covered: bool,
    locked: bool,
    /// The characters, from back to front.
    actors: Vec<Actor>,
    pointer: Pointer,
    /// When they were moved last, unless they are hidden.
    moved: Option<Instant>,
    /// How long they have been shown, in seconds.
    pub time: f32,
}

/// A character and what it has to do.
struct Actor {
    character: Character,
    model: PathBuf,
    seat: Option<Seat>,
    /// How it rests, unless that is standing idle.
    posture: Option<Motion>,
    /// What it plays until that ends or another one comes.
    gesture: Option<Motion>,
    /// What it was given to play last.
    given: Option<Motion>,
    /// Whether the desktop knows that its model cannot be shown.
    missing: bool,
}

impl Actor {
    fn new(loader: &Loader, id: String, look: Look) -> Self {
        let mut actor = Self {
            character: Character::new(id, look.size, look.place),
            model: PathBuf::new(),
            seat: None,
            posture: None,
            gesture: None,
            given: None,
            missing: false,
        };
        actor.wear(loader, look.model);
        actor
    }

    fn wear(&mut self, loader: &Loader, model: PathBuf) {
        self.character.wear(loader, model.clone());
        self.model = model;
        self.given = None;
        self.missing = false;
    }

    /// Plays `motion` once from its start, even when it plays already.
    fn play(&mut self, motion: Motion) {
        self.gesture = Some(motion);
        self.given = None;
    }

    /// Stands at `place`, and no longer sits where it did.
    fn stand(&mut self, place: Place) {
        self.rise();
        self.character.place = place;
    }

    /// Leaves the window it sits on, if it does.
    fn rise(&mut self) {
        if self.seat.take().is_some() {
            self.posture = None;
        }
    }

    /// Takes in what was read and plays what matters most now.
    fn act(&mut self, loader: &Loader, motions: &Catalog, carried: bool, busy: Option<Role>) {
        self.character.poll();
        if self.character.over() && self.given == self.gesture {
            self.gesture = None;
        }
        // A state plays its motion for as long as it lasts.
        let state = |role| {
            let motion = motions.role(role).or_else(|| motions.role(Role::Idle));
            motion.map(|motion| Motion {
                looping: true,
                ..motion.clone()
            })
        };
        let motion = match (&self.gesture, busy) {
            _ if carried => state(Role::Drag),
            (Some(gesture), _) => Some(gesture.clone()),
            (None, Some(role)) => state(role),
            (None, None) => self.posture.clone().or_else(|| state(Role::Idle)),
        };
        if motion != self.given {
            self.given.clone_from(&motion);
            self.character.play(loader, motion);
        }
    }
}

impl Stage {
    pub(super) fn new(backstage: Backstage) -> Result<Self> {
        Ok(Self {
            backstage,
            loader: Loader::new()?,
            outputs: Vec::new(),
            covered: false,
            locked: false,
            actors: Vec::new(),
            pointer: Pointer::default(),
            moved: None,
            time: 0.,
        })
    }

    /// Whether the desktop is closing.
    pub(super) fn stopped(&self) -> bool {
        self.backstage.stop.is_cancelled()
    }

    pub(super) fn output(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|output| output.name == name)
    }

    /// Adds an output, or changes the one with its name.
    pub(super) fn set_output(&mut self, output: Output) {
        let known = self.outputs.iter_mut().find(|o| o.name == output.name);
        match known {
            Some(known) => *known = output,
            None => self.outputs.push(output),
        }
    }

    pub(super) fn remove_output(&mut self, name: &str) {
        self.outputs.retain(|output| output.name != name);
        self.let_go();
    }

    /// Whether anybody could see a character now.
    fn visible(&self) -> bool {
        let shows = |output: &Output| output.buffer_size().is_some();
        !self.covered && !self.locked && self.outputs.iter().any(shows)
    }

    /// The characters to draw, from back to front.
    pub(super) fn characters(&self) -> impl Iterator<Item = &Character> {
        let visible = self.visible();
        let characters = self.actors.iter().map(|actor| &actor.character);
        characters.filter(move |character| visible && character.state() == State::Ready)
    }

    /// The part of `output` each character takes up, from back to front.
    pub(super) fn regions(&self, output: &Output) -> impl Iterator<Item = (&str, Rect)> {
        self.characters().filter_map(|character| {
            let footprint = footprint(character.head()?, character.placement?)?;
            Some((character.id.as_str(), output.clip(footprint)?))
        })
    }

    /// How long until the next frame. A scene with nothing to show only looks
    /// for changes.
    pub(super) fn interval(&self) -> Duration {
        let mut characters = self.actors.iter().map(|actor| &actor.character);
        let lively = !self.backstage.speaker.heard().borrow().companion.is_empty()
            || self.holds()
            || characters.clone().any(Character::gesturing);
        let drawn = characters.any(|character| character.state() != State::Failed);
        let frames = match (self.visible() && drawn, lively) {
            (false, _) => 4,
            (true, false) => 24,
            (true, true) => 60,
        };
        Duration::from_secs(1) / frames
    }

    /// Takes in what changed and moves everybody on to `now`.
    pub(super) fn tick(&mut self, now: Instant, gpu: Option<&Graphics>) {
        self.follow_cast();
        while let Ok(Cued {
            character,
            cue,
            done,
        }) = self.backstage.cues.try_recv()
        {
            let _unread = done.send(self.perform(&character, cue));
        }
        let screen = *self.backstage.screen.borrow();
        self.covered = screen.covered;
        // While nobody tells whether the screen is locked, the last answer holds.
        self.locked = screen.locked.unwrap_or(self.locked);
        let visible = self.visible();
        if !visible {
            self.let_go();
        }
        self.follow_seats();
        let (busy, role) = self.backstage.busy.borrow().clone();
        for actor in &mut self.actors {
            let id = &actor.character.id;
            let (carried, role) = (self.pointer.carries(id), role.filter(|_| *id == busy));
            actor.act(&self.loader, &self.backstage.motions, carried, role);
        }
        let before = std::mem::replace(&mut self.moved, visible.then_some(now));
        if visible {
            let dt = before.map_or(0., |before| (now - before).as_secs_f32().min(2.));
            self.frame(dt, gpu);
        }
        self.report();
    }

    fn frame(&mut self, dt: f32, gpu: Option<&Graphics>) {
        self.time += dt;
        for (index, Actor { character, .. }) in self.actors.iter_mut().enumerate() {
            let depth = index as f32 * 1000.;
            character.lip = self.backstage.speaker.lip(&character.id);
            character.placement =
                Placement::new(&character.place, character.size, &self.outputs, depth);
            character.frame(dt, gpu);
        }
    }

    /// Makes the characters those of the cast. One that stays goes on with what
    /// it was doing, where it is.
    fn follow_cast(&mut self) {
        if !self.backstage.cast.has_changed().unwrap_or(false) {
            return;
        }
        let cast = self.backstage.cast.borrow_and_update().clone();
        self.actors
            .retain(|actor| cast.contains_key(&actor.character.id));
        for (id, look) in cast {
            match self.actors.iter_mut().find(|a| a.character.id == id) {
                Some(actor) => {
                    actor.character.size = look.size;
                    if actor.model != look.model {
                        actor.wear(&self.loader, look.model);
                    }
                }
                None => self.actors.push(Actor::new(&self.loader, id, look)),
            }
        }
    }

    fn actor(&mut self, id: &str) -> Option<&mut Actor> {
        self.actors.iter_mut().find(|a| a.character.id == id)
    }

    fn perform(&mut self, id: &str, cue: Cue) -> Result<()> {
        if let Cue::Place {
            output: Some(name), ..
        } = &cue
        {
            let names = || self.outputs.iter().map(|output| output.name.as_str());
            ensure!(
                names().any(|known| known == name),
                "there is no monitor {name}, only {}",
                names().collect::<Vec<_>>().join(", ")
            );
        }
        let actors = &mut self.actors;
        let actor = actors.iter_mut().find(|actor| actor.character.id == id);
        let actor = actor.context("this companion has no avatar here")?;
        let character = &mut actor.character;
        match cue {
            Cue::Motion(motion) if motion.looping && motion.resting => {
                actor.posture = Some(motion);
                actor.gesture = None;
            }
            Cue::Motion(motion) => actor.play(motion),
            Cue::Expression(name) => character.expression = name.filter(|name| name != NEUTRAL),
            Cue::LookAt(angles) => character.gaze = angles,
            Cue::Place { output, position } => {
                let output = output.or_else(|| character.place.output.take());
                let position = Some(position);
                actor.stand(Place { output, position });
                self.settled(id);
            }
            Cue::Center => {
                actor.stand(Place::default());
                self.settled(id);
            }
            Cue::Sit => {
                let origin = Placement::new(&character.place, character.size, &self.outputs, 0.)
                    .context("there is no monitor")?
                    .origin;
                let seat = Seat::at(origin.x).context("there is no window in front to sit on")?;
                actor.seat = Some(seat);
            }
            Cue::Attach {
                id,
                attachment,
                duration,
            } => character.attach(&self.loader, id, attachment, duration)?,
            Cue::Detach { id } => character.detach(&id),
        }
        Ok(())
    }

    /// Has the desktop remember where a character stands now.
    fn settled(&mut self, id: &str) {
        if let Some(actor) = self.actor(id) {
            let place = actor.character.place.clone();
            let character = id.to_owned();
            let audience = &self.backstage.audience;
            audience.ask(Action::Moved { character, place });
        }
    }

    /// Keeps whoever sits on a window there, and stands up who lost it.
    fn follow_seats(&mut self) {
        for actor in &mut self.actors {
            let Some(seat) = &actor.seat else { continue };
            match seat.place(&self.outputs) {
                Some(place) => actor.character.place = place,
                None => {
                    let output = actor.character.place.output.take();
                    actor.stand(Place {
                        output,
                        position: None,
                    });
                }
            }
        }
    }

    /// Says who is shown, whose model cannot be, and where the heads are.
    fn report(&mut self) {
        for actor in &mut self.actors {
            let failed = actor.character.state() == State::Failed;
            if failed && !std::mem::replace(&mut actor.missing, true) {
                let id = actor.character.id.clone();
                let audience = &self.backstage.audience;
                audience.ask(Action::AvatarUnavailable(id));
            }
        }
        let characters = || self.actors.iter().map(|actor| &actor.character);
        let ready = || characters().filter(|character| character.state() == State::Ready);
        self.backstage.shown.send_if_modified(|shown| {
            let told = shown.as_ref().is_some_and(|shown| {
                shown.len() == ready().count() && ready().all(|c| shown.contains_key(&c.id))
            });
            if !told {
                *shown = Some(ready().map(|c| (c.id.clone(), c.expressions())).collect());
            }
            !told
        });
        let heads: Heads = self
            .characters()
            .filter_map(|character| {
                let head = character.head()?.round().as_ivec2();
                Some((character.id.clone(), head.to_array()))
            })
            .collect();
        self.backstage.heads.send_if_modified(|told| {
            let near = |a: i32, b: i32| a.abs_diff(b) < HEAD_STEP;
            let still = heads.len() == told.len()
                && heads.iter().all(|(id, [x, y])| {
                    told.get(id)
                        .is_some_and(|[old_x, old_y]| near(*x, *old_x) && near(*y, *old_y))
                });
            if !still {
                *told = heads;
            }
            !still
        });
    }
}

/// The column a standing character takes up between its head and its feet, with
/// room for its arms on either side.
fn footprint(head: Vec2, placement: Placement) -> Option<Rect> {
    let reach = 0.45 * placement.scale;
    let rect = Rect {
        min: Vec2::new(
            head.x.min(placement.origin.x) - reach,
            head.y - 0.15 * placement.scale,
        ),
        max: Vec2::new(head.x.max(placement.origin.x) + reach, placement.origin.y),
    };
    rect.min.cmplt(rect.max).all().then_some(rect)
}

#[cfg(test)]
mod tests;
