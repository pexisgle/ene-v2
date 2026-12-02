mod actor;
#[cfg(windows)]
pub(crate) mod perch;

use crate::overlay::{
    core::{
        avatar::{AvatarEvent, Command, Event, Request},
        frame::AvatarFrameState,
        pacing::FrameRate,
    },
    desktop::{HitRegions, Input, Layout, Output, Placement, Pointer},
};
use anyhow::Result;
use ene_vrm_wgpu::{
    FrameOutput,
    character::{Character, Loader},
    gpu::Graphics,
};
use std::{collections::HashMap, sync::Arc, time::Instant};

pub(crate) struct Control {
    requests: flume::Receiver<Request>,
    output: flume::Sender<Event>,
    frame: Arc<AvatarFrameState>,
    loader: Loader,
    layout: Option<Layout>,
    /// What the renderer reported while polling and animating this frame.
    renderer: Vec<FrameOutput>,
    /// What the overlay reports on its own, such as drags and lost perches.
    events: Vec<Event>,
    pub outputs: Vec<Output>,
    pub characters: Vec<Character>,
    pub regions: HashMap<u64, HitRegions>,
    #[cfg(windows)]
    perches: HashMap<u64, perch::Perched>,
    pub pointer: Pointer,
    next_key: u64,
    pub rate: FrameRate,
    pub obscured: bool,
    last_frame: Option<Instant>,
    pub time: f32,
    #[cfg(windows)]
    last_perch: Option<Instant>,
}

impl Control {
    pub fn new(
        requests: flume::Receiver<Request>,
        output: flume::Sender<Event>,
        frame: Arc<AvatarFrameState>,
        layout: Option<Layout>,
    ) -> Result<Self> {
        Ok(Self {
            requests,
            output,
            frame,
            loader: Loader::new()?,
            layout,
            renderer: Vec::new(),
            events: Vec::new(),
            outputs: Vec::new(),
            characters: Vec::new(),
            regions: HashMap::new(),
            #[cfg(windows)]
            perches: HashMap::new(),
            pointer: Pointer::default(),
            next_key: 0,
            rate: FrameRate::Paused,
            obscured: false,
            last_frame: None,
            time: 0.,
            #[cfg(windows)]
            last_perch: None,
        })
    }

    pub fn ready(&self) -> Result<()> {
        self.output.try_send(Event::Ready)?;
        Ok(())
    }

    pub fn remove_output(&mut self, key: u64) {
        self.outputs.retain(|output| output.key != key);
        self.regions.remove(&key);
        self.cancel_pointer();
    }

    pub fn set_output(&mut self, output: Output) {
        if let Some(previous) = self
            .outputs
            .iter_mut()
            .find(|previous| previous.key == output.key)
        {
            *previous = output;
        } else {
            self.outputs.push(output);
        }
    }

    pub fn input(&mut self, input: Input) {
        if let Some(key) = self.pointer.input(
            input,
            &self.outputs,
            &self.regions,
            &mut self.characters,
            &mut self.events,
        ) && let Some(store) = &mut self.layout
            && let Some(actor) = self.characters.iter().find(|actor| actor.key == key)
        {
            store.moved(&actor.id, &actor.config);
        }
    }

    pub fn cancel_pointer(&mut self) {
        self.pointer.cancel(&self.characters, &mut self.events);
    }

    /// Processes commands even when there is no monitor or frames are paused.
    /// None ends the scene; Some(false) presents a cleared surface if needed.
    pub fn tick(&mut self, now: Instant, gpu: Option<&Graphics>) -> Result<Option<bool>> {
        if !self.requests()? {
            return Ok(None);
        }
        let has_output = self
            .outputs
            .iter()
            .any(|output| output.buffer_size().is_some());
        for character in &mut self.characters {
            character.poll(has_output, &mut self.renderer);
        }
        // A grabbed character is being carried, so it is no longer seated on the
        // window edge it was resting on.
        #[cfg(windows)]
        if self.pointer.captured() {
            self.release_perch();
        }
        let covered = self.obscured || self.frame.locked();
        if covered {
            self.cancel_pointer();
        }
        let rate = FrameRate::select(
            self.characters
                .iter()
                .any(|character| character.needs_frame(has_output)),
            self.frame.playing()
                || self.pointer.captured()
                || self.characters.iter().any(Character::gesturing),
            covered,
        );
        if self.rate != rate {
            tracing::debug!(
                fps = rate.fps(),
                obscured = self.obscured,
                "overlay cadence changed"
            );
            self.rate = rate;
        }
        self.frame.speaking(|speaker, rms| {
            for actor in &mut self.characters {
                actor.lip = if actor.id == speaker { rms } else { 0. };
            }
        });
        self.update_avatars(now, gpu);
        self.publish()?;
        Ok(Some(self.rate != FrameRate::Paused))
    }

    fn update_avatars(&mut self, now: Instant, gpu: Option<&Graphics>) {
        let active = self.rate != FrameRate::Paused;
        let previous = std::mem::replace(&mut self.last_frame, active.then_some(now));
        let dt = previous.map_or(0., |previous| {
            now.saturating_duration_since(previous)
                .as_secs_f32()
                .min(2.)
        });
        self.time += dt;
        #[cfg(windows)]
        self.follow_perches(now);
        if active {
            for (index, character) in self.characters.iter_mut().enumerate() {
                character.placement =
                    Placement::new(&character.config, &self.outputs, index as f32 * 1000.);
                character.frame(dt, gpu, &mut self.renderer);
            }
        }
        for screen in &self.outputs {
            let regions = self.regions.entry(screen.key).or_default();
            if active {
                regions.update(screen, &self.characters);
            } else {
                regions.0.clear();
            }
        }
    }

    fn requests(&mut self) -> Result<bool> {
        for _ in 0..64 {
            let Request { id, command } = match self.requests.try_recv() {
                Ok(request) => request,
                Err(flume::TryRecvError::Empty) => break,
                Err(flume::TryRecvError::Disconnected) => return self.stop(),
            };
            let quitting = matches!(command, Command::Quit {});
            let result = self.command(command, id);
            match (id, result) {
                (_, Ok(Reply::Deferred)) => {}
                (Some(id), result) => send(
                    &self.output,
                    Event::Reply {
                        id,
                        accepted: result.is_ok(),
                    },
                )?,
                (None, Err(error)) => tracing::warn!(%error, "dropped a one-way command"),
                _ => {}
            }
            if quitting {
                return self.stop();
            }
        }
        Ok(true)
    }

    fn stop(&mut self) -> Result<bool> {
        for actor in &mut self.characters {
            actor.cancel(&mut self.renderer);
        }
        if !self.output.is_disconnected() {
            self.publish()?;
        }
        Ok(false)
    }

    fn publish(&mut self) -> Result<()> {
        for output in self.renderer.drain(..) {
            let event = Event::from(output);
            if let Event::Avatar(AvatarEvent::State { status, .. }) = &event {
                tracing::debug!(?status, "avatar model state changed");
            }
            send(&self.output, event)?;
        }
        for event in self.events.drain(..) {
            send(&self.output, event)?;
        }
        Ok(())
    }
}

enum Reply {
    Immediate,
    Deferred,
}

fn send(out: &flume::Sender<Event>, event: Event) -> Result<()> {
    match out.try_send(event) {
        Ok(()) | Err(flume::TrySendError::Full(Event::Avatar(AvatarEvent::Head { .. }))) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests;
