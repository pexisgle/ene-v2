//! Applying ordered client commands to renderer state.

use super::{Control, Reply};
use crate::character::{AvatarState, Character, Config, validate_config};
use anyhow::{Context, Result, ensure};
use ene_client_core::avatar::{Command, PlacementChanges};

impl Control {
    pub(super) fn command(&mut self, command: Command, request: Option<u64>) -> Result<Reply> {
        match command {
            Command::Add { character, config } => self.add(character, config)?,
            Command::Set { character, config } => {
                let index = self.index(&character)?;
                self.set(index, config)?;
            }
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
            } => {
                let index = self.index(&character)?;
                let actor = &mut self.characters[index];
                let config = Config {
                    motion,
                    looping,
                    ..actor.config.clone()
                };
                validate_config(&config)?;
                if matches!(actor.state, AvatarState::Error(_)) {
                    actor.config = config;
                    actor.reload(&self.loader, request, &mut self.events);
                } else {
                    actor.queue_motion(
                        &self.loader,
                        config.motion,
                        looping,
                        request,
                        &mut self.events,
                    )?;
                }
                return Ok(Reply::Deferred);
            }
            Command::Get {} => {
                return Ok(Reply::Immediate(Some(super::snapshot::snapshot(
                    &self.characters,
                    &self.outputs,
                    self.rate,
                ))));
            }
            Command::Remove { character } => {
                let index = self.index(&character)?;
                if self.pointer.target() == Some(self.characters[index].key) {
                    self.cancel_pointer();
                }
                let mut actor = self.characters.remove(index);
                actor.cancel("a newer operation superseded this motion", &mut self.events);
            }
            Command::Center { character, monitor } => {
                let index = self.index(&character)?;
                self.position(index, monitor, None)?;
            }
            Command::Resize {
                character,
                size_percent,
            } => {
                ensure!(
                    (50. ..=200.).contains(&size_percent),
                    "invalid avatar scale"
                );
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
                        return Ok(Reply::Immediate(None));
                    }
                    self.position(index, monitor, None)?;
                }
            }
            Command::Quit {} => {}
        }
        Ok(Reply::Immediate(None))
    }

    fn index(&self, id: &str) -> Result<usize> {
        self.characters
            .iter()
            .position(|actor| actor.id == id)
            .context("unknown character")
    }

    fn add(&mut self, id: String, mut config: Config) -> Result<()> {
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
        actor.reload(&self.loader, None, &mut self.events);
        self.characters.push(actor);
        Ok(())
    }

    fn set(&mut self, index: usize, mut config: Config) -> Result<()> {
        validate_config(&config)?;
        let actor = &mut self.characters[index];
        let changed_motion = actor.config.motion != config.motion;
        if matches!(actor.state, AvatarState::Error(_))
            || actor.config.model != config.model
            || (actor.state == AvatarState::Loading && changed_motion)
        {
            actor.config = config;
            actor.reload(&self.loader, None, &mut self.events);
        } else if changed_motion {
            let path = std::mem::replace(&mut config.motion, actor.config.motion.clone());
            let looping = std::mem::replace(&mut config.looping, actor.config.looping);
            actor.queue_motion(&self.loader, path, looping, None, &mut self.events)?;
            actor.config = config;
        } else {
            if actor.state != AvatarState::Loading {
                actor.cancel("a newer operation superseded this motion", &mut self.events);
            }
            actor.config = config;
        }
        Ok(())
    }

    fn update(
        &mut self,
        index: usize,
        mut config: Config,
        placement: PlacementChanges,
    ) -> Result<()> {
        let actor = &mut self.characters[index];
        if !placement.monitor {
            config.monitor.clone_from(&actor.config.monitor);
        }
        if !placement.position {
            config.position = actor.config.position;
        }
        if config.model == actor.config.model && !matches!(actor.state, AvatarState::Error(_)) {
            validate_config(&config)?;
            actor.config.size_percent = config.size_percent;
            actor.config.monitor = config.monitor;
            actor.config.position = config.position;
        } else {
            self.set(index, config)?;
        }
        let actor = &self.characters[index];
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
            position.is_none_or(|point| point
                .into_iter()
                .all(|v| v.is_finite() && v.abs() <= 1_000_000.)),
            "place requires finite logical coordinates"
        );
        let actor = &mut self.characters[index];
        if position.is_none() || monitor.is_some() {
            actor.config.monitor = monitor;
        }
        actor.config.position = position;
        #[cfg(windows)]
        {
            actor.perch = None;
        }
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
