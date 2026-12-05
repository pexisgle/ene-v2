//! The command and event vocabulary the desktop shares with its overlay thread.

pub use ene_vrm_wgpu::{
    AvatarEvent, AvatarStatus, CharacterConfig, EmitterConfig, FrameOutput, Output, Placement,
    PropConfig, Rect, TouchRegion,
};

use std::path::PathBuf;

#[derive(Debug)]
pub struct Request {
    pub id: Option<u64>,
    pub command: Command,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlacementChanges {
    pub monitor: bool,
    pub position: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Add {
        character: String,
        config: CharacterConfig,
    },
    /// Preserves local placement fields whose bindings did not change.
    Update {
        character: String,
        config: CharacterConfig,
        placement: PlacementChanges,
    },
    Motion {
        character: String,
        motion: Option<String>,
        looping: bool,
        /// The motion keeps the character at rest rather than gesturing.
        resting: bool,
    },
    Remove {
        character: String,
    },
    Center {
        character: String,
        monitor: Option<String>,
    },
    Expression {
        character: String,
        /// `null` clears the face back to neutral.
        name: Option<String>,
    },
    Resize {
        character: String,
        size_percent: f32,
    },
    /// Sets or clears direct gaze angles in degrees (`None` returns gaze to animation/neutral).
    LookAt {
        character: String,
        yaw_deg: Option<f32>,
        pitch_deg: Option<f32>,
    },
    /// Moves the character's foot position on an optional target monitor (logical pixels).
    Place {
        character: String,
        monitor: Option<String>,
        position: [f32; 2],
        follow_foreground: bool,
    },
    /// Shows, moves over `duration` seconds or (with `prop: None`) removes a
    /// model attached to the character.
    Prop {
        character: String,
        id: String,
        prop: Option<PropConfig>,
        duration: f32,
    },
    /// Starts, changes or (with `emitter: None`) stops particles on the character.
    Emitter {
        character: String,
        id: String,
        emitter: Option<EmitterConfig>,
    },
    Quit {},
}

/// What the overlay thread reports back to the desktop.
#[derive(Debug)]
pub enum Event {
    /// The scene is presenting frames; commands are answered from now on.
    Ready,
    Reply {
        id: u64,
        accepted: bool,
    },
    /// A rendering event the VRM renderer produced for a character.
    Avatar(AvatarEvent),
    Click {
        character: String,
        touch: Option<TouchRegion>,
    },
    Menu {
        character: String,
        monitor: String,
        position: [i32; 2],
    },
    Drag {
        character: String,
        active: bool,
    },
    Files {
        character: String,
        paths: Vec<PathBuf>,
    },
    #[cfg_attr(not(windows), allow(dead_code))]
    PerchLost {
        character: String,
    },
}

impl From<FrameOutput> for Event {
    fn from(output: FrameOutput) -> Self {
        match output {
            FrameOutput::Ready => Self::Ready,
            FrameOutput::Reply { id, accepted } => Self::Reply { id, accepted },
            FrameOutput::Event(event) => Self::Avatar(event),
        }
    }
}
