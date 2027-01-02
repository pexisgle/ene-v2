//! A seat on the top edge of another application's window.

use ene_platform_os::perch::ForegroundWindow;
use ene_vrm_wgpu::{Output, Place};
use glam::Vec2;

pub(super) struct Seat {
    window: ForegroundWindow,
    /// How far along the edge, from 0 to 1, so it stays there when the window
    /// is resized.
    along: f32,
}

impl Seat {
    /// The seat at `x` on the desktop, on the window in front.
    pub(super) fn at(x: f32) -> Option<Self> {
        let window = ForegroundWindow::current()?;
        let edge = window.bounds()?;
        let along = (x - edge.x as f32) / edge.width.max(1) as f32;
        Some(Self {
            window,
            along: along.clamp(0., 1.),
        })
    }

    /// Where the seat is now, unless the window or its edge is gone.
    pub(super) fn place(&self, outputs: &[Output]) -> Option<Place> {
        let edge = self.window.bounds()?;
        let x = edge.x as f32 + edge.width as f32 * self.along;
        let point = Vec2::new(x, edge.y as f32);
        let mut outputs = outputs.iter();
        let output = outputs.find(|output| output.bounds().contains(point))?;
        Some(Place {
            output: Some(output.name.clone()),
            position: Some(output.logical_position(point).to_array()),
        })
    }
}
