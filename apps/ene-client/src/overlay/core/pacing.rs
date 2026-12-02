//! Refresh rates for the companion overlay.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameRate {
    Paused,
    Idle,
    Active,
}

impl FrameRate {
    pub fn select(has_work: bool, active: bool, obscured: bool) -> Self {
        if obscured || !has_work {
            Self::Paused
        } else if active {
            Self::Active
        } else {
            Self::Idle
        }
    }

    pub fn fps(self) -> u32 {
        match self {
            Self::Paused => 0,
            Self::Idle => 24,
            Self::Active => 60,
        }
    }

    /// Keep handling topology and commands while the cameras are stopped.
    pub fn interval(self) -> Duration {
        match self {
            Self::Paused => Duration::from_millis(250),
            rate => Duration::from_secs_f64(1.0 / f64::from(rate.fps())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_wins_and_recovery_uses_the_current_activity() {
        assert_eq!(FrameRate::select(false, false, false), FrameRate::Paused);
        assert_eq!(FrameRate::select(true, false, false), FrameRate::Idle);
        assert_eq!(FrameRate::select(true, true, false), FrameRate::Active);
        assert_eq!(FrameRate::select(true, true, true), FrameRate::Paused);
        assert_eq!(FrameRate::select(true, false, false), FrameRate::Idle);
    }
}
