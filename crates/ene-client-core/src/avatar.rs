//! In-process character commands, model status and overlay events.

#[derive(Clone, Debug, PartialEq)]
pub struct CharacterConfig {
    pub model: String,
    pub motion: Option<String>,
    pub playing: bool,
    pub looping: bool,
    pub monitor: Option<String>,
    /// Foot position in logical pixels from the monitor's top-left corner.
    pub position: Option<[f32; 2]>,
    /// 100 draws 1 m as 320 logical pixels.
    pub size_percent: f32,
}

impl Default for CharacterConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            motion: None,
            playing: true,
            looping: true,
            monitor: None,
            position: None,
            size_percent: 100.,
        }
    }
}

impl CharacterConfig {
    pub fn for_model(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::default()
        }
    }

    pub fn with_scale(&self, size_percent: f32) -> Self {
        let mut next = self.clone();
        next.size_percent = size_percent.clamp(50., 200.);
        next
    }
}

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
    Set {
        character: String,
        config: CharacterConfig,
    },
    /// Updates the configuration, preserving local placement fields whose
    /// bindings did not change. `Set` replaces the entire configuration.
    Update {
        character: String,
        config: CharacterConfig,
        placement: PlacementChanges,
    },
    Motion {
        character: String,
        motion: Option<String>,
        looping: bool,
    },
    Get {},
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
    Quit {},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarStatus {
    Loading,
    Ready,
    Suspended,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarEvent {
    State {
        character: String,
        status: AvatarStatus,
        error: Option<String>,
        expressions: Vec<String>,
    },
    Finished {
        character: String,
        /// The motion request that began this playback, when there was one.
        request_id: Option<u64>,
    },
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
    PerchLost {
        character: String,
    },
    Files {
        character: String,
        paths: Vec<std::path::PathBuf>,
    },
    Head {
        character: String,
        position: [i32; 2],
    },
}

impl AvatarEvent {
    pub fn character(&self) -> &str {
        match self {
            Self::State { character, .. }
            | Self::Finished { character, .. }
            | Self::Click { character, .. }
            | Self::Menu { character, .. }
            | Self::Drag { character, .. }
            | Self::Head { character, .. }
            | Self::Files { character, .. }
            | Self::PerchLost { character } => character,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchRegion {
    Head,
    Body,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Rejected(pub String);

#[derive(Debug)]
pub enum FrameOutput {
    Ready,
    Reply {
        id: u64,
        result: Result<Option<RendererSnapshot>, Rejected>,
    },
    Event(AvatarEvent),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CharacterSnapshot {
    pub character: String,
    pub status: AvatarStatus,
    pub error: Option<String>,
    pub config: CharacterConfig,
    pub expression: Option<String>,
    pub lip: f32,
    pub lip_level: f32,
    pub expression_weight: f32,
    pub animation_times: Vec<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorSnapshot {
    pub name: String,
    pub origin: [f32; 2],
    pub size: [f32; 2],
    pub units_per_logical_pixel: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RendererSnapshot {
    pub characters: Vec<CharacterSnapshot>,
    pub monitors: Vec<MonitorSnapshot>,
    pub fps: u32,
}
