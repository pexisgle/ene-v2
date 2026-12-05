//! Applying ordered client commands to renderer state.

use super::{Control, Reply};
use crate::overlay::core::avatar::{CharacterConfig, Command, PlacementChanges};
use anyhow::{Context, Result, ensure};
use ene_vrm_wgpu::character::{
    AvatarState, Character, valid_position, valid_size, validate_config,
};

impl Control {
    pub(super) fn command(&mut self, command: Command, request: Option<u64>) -> Result<Reply> {
        match command {
            Command::Add { character, config } => self.add(character, config)?,
            Command::Update {
                character,
                config,
                placement,
            } => {
                let index = self.index(&character)?;
                self.update(index, config, placement)?;
            }
            Command::Motion {
                character,
                motion,
                looping,
                resting,
            } => {
                let index = self.index(&character)?;
                let actor = &mut self.characters[index];
                let config = CharacterConfig {
                    motion,
                    looping,
                    resting,
                    ..actor.config.clone()
                };
                validate_config(&config)?;
                if matches!(actor.state, AvatarState::Error(_)) {
                    actor.config = config;
                    actor.reload(&self.loader, request, &mut self.renderer);
                } else {
                    actor.queue_motion(
                        &self.loader,
                        config.motion,
                        (looping, resting),
                        request,
                        &mut self.renderer,
                    )?;
                }
                return Ok(Reply::Deferred);
            }
            Command::Remove { character } => {
                let index = self.index(&character)?;
                if self.pointer.target() == Some(self.characters[index].key) {
                    self.cancel_pointer();
                }
                let mut actor = self.characters.remove(index);
                #[cfg(windows)]
                self.perches.remove(&actor.key);
                actor.cancel(&mut self.renderer);
            }
            Command::Center { character, monitor } => {
                let index = self.index(&character)?;
                self.position(index, monitor, None)?;
            }
            Command::Resize {
                character,
                size_percent,
            } => {
                ensure!(valid_size(size_percent), "invalid avatar scale");
                let index = self.index(&character)?;
                self.characters[index].config.size_percent = size_percent;
            }
            Command::Expression { character, name } => {
                ensure!(
                    name.as_ref()
                        .is_none_or(|name| !name.trim().is_empty() && name.len() <= 64),
                    "invalid expression name"
                );
                let index = self.index(&character)?;
                self.characters[index].expression = name;
            }
            Command::Prop {
                character,
                id,
                prop,
                duration,
            } => {
                ensure!(!id.is_empty() && id.len() <= 128, "invalid prop id");
                let index = self.index(&character)?;
                self.characters[index].set_prop(&self.loader, id, prop, duration)?;
            }
            Command::Emitter {
                character,
                id,
                emitter,
            } => {
                ensure!(!id.is_empty() && id.len() <= 128, "invalid emitter id");
                let index = self.index(&character)?;
                self.characters[index].set_emitter(id, emitter)?;
            }
            Command::LookAt {
                character,
                yaw_deg,
                pitch_deg,
            } => {
                let index = self.index(&character)?;
                self.characters[index].gaze = gaze(yaw_deg, pitch_deg)?;
            }
            Command::Place {
                character,
                monitor,
                position,
                follow_foreground,
            } => {
                let index = self.index(&character)?;
                self.position(index, monitor.clone(), Some(position))?;
                if follow_foreground {
                    #[cfg(windows)]
                    if self.attach(index) {
                        return Ok(Reply::Immediate);
                    }
                    self.position(index, monitor, None)?;
                }
            }
            Command::Quit {} => {}
        }
        Ok(Reply::Immediate)
    }

    fn index(&self, id: &str) -> Result<usize> {
        self.characters
            .iter()
            .position(|actor| actor.id == id)
            .context("unknown character")
    }

    fn add(&mut self, id: String, mut config: CharacterConfig) -> Result<()> {
        validate_config(&config)?;
        ensure!(
            !id.is_empty() && id.len() <= 128 && self.index(&id).is_err(),
            "invalid or duplicate character id"
        );
        if let Some(layout) = &mut self.layout {
            layout.restore(&id, &mut config);
        }
        self.next_key += 1;
        let mut actor = Character::new(self.next_key, id, config);
        actor.reload(&self.loader, None, &mut self.renderer);
        self.characters.push(actor);
        Ok(())
    }

    /// Applies an update without moving fields the change did not bind, so a
    /// rejected config leaves the renderer exactly as it was.
    fn update(
        &mut self,
        index: usize,
        mut config: CharacterConfig,
        placement: PlacementChanges,
    ) -> Result<()> {
        let actor = &mut self.characters[index];
        if !placement.monitor {
            config.monitor.clone_from(&actor.config.monitor);
        }
        if !placement.position {
            config.position = actor.config.position;
        }
        validate_config(&config)?;
        let error = matches!(actor.state, AvatarState::Error(_));
        let reload = error || config.model != actor.config.model;
        if reload {
            actor.config = config;
            actor.reload(&self.loader, None, &mut self.renderer);
        } else {
            actor.config.size_percent = config.size_percent;
            actor.config.monitor = config.monitor;
            actor.config.position = config.position;
        }
        // An explicit rebinding, or a new model, replaces whatever seat the
        // character held on a foreground window.
        #[cfg(windows)]
        if reload || placement.monitor || placement.position {
            self.perches.remove(&actor.key);
        }
        if (placement.monitor || placement.position)
            && let Some(layout) = &mut self.layout
        {
            layout.rebind(&actor.id, placement, &actor.config);
        }
        Ok(())
    }

    fn position(
        &mut self,
        index: usize,
        monitor: Option<String>,
        position: Option<[f32; 2]>,
    ) -> Result<()> {
        ensure!(
            valid_position(position),
            "place requires finite logical coordinates"
        );
        let actor = &mut self.characters[index];
        if position.is_none() || monitor.is_some() {
            actor.config.monitor = monitor;
        }
        actor.config.position = position;
        #[cfg(windows)]
        self.perches.remove(&actor.key);
        if let Some(layout) = &mut self.layout {
            layout.moved(&actor.id, &actor.config);
        }
        Ok(())
    }
}

fn gaze(yaw: Option<f32>, pitch: Option<f32>) -> Result<Option<(f32, f32)>> {
    if yaw.is_none() && pitch.is_none() {
        return Ok(None);
    }
    let (yaw, pitch) = (yaw.unwrap_or(0.), pitch.unwrap_or(0.));
    ensure!(
        (-90. ..=90.).contains(&yaw) && (-60. ..=60.).contains(&pitch),
        "look_at requires finite angles within yaw [-90, 90] and pitch [-60, 60]"
    );
    Ok(Some((yaw, pitch)))
}
