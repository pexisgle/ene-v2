//! What the overlay's windows need from Windows.

use super::{Native, Run};
use crate::overlay::stage::Stage;
use anyhow::Result;
use ene_platform_os::window::OwnWindow;
use ene_vrm_wgpu::Output;
use glam::Vec2;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event_loop::ActiveEventLoop,
    monitor::MonitorHandle,
    platform::windows::WindowAttributesExtWindows as _,
    window::{Window, WindowLevel},
};

/// How often the monitors are looked up, which asks the compositor each time.
const LOOK: Duration = Duration::from_millis(250);

/// The monitors as they were looked up last.
#[derive(Default)]
pub(super) struct Monitors {
    looked: Option<Instant>,
    found: Vec<MonitorHandle>,
}

/// A window over one monitor, which lets the pointer through except where a
/// character is.
pub(super) struct Edge {
    window: Arc<Window>,
    monitor: MonitorHandle,
    /// Whether it takes the pointer now, once Windows was told.
    touchable: Option<bool>,
}

impl Run {
    /// Keeps one window over each monitor.
    pub(super) fn sync(&mut self, event_loop: &ActiveEventLoop, now: Instant) -> Result<()> {
        let looked = self.monitors.looked;
        if looked.is_none_or(|looked| now - looked >= LOOK) {
            self.monitors.looked = Some(now);
            self.monitors.found = event_loop.available_monitors().collect();
        }
        let stage = &mut self.stage;
        self.windows.retain(|_, window| {
            let there = self.monitors.found.contains(&window.edge.monitor);
            if !there {
                stage.remove_output(&window.output);
            }
            there
        });
        for monitor in self.monitors.found.clone() {
            let output = output(&monitor);
            if self.stage.output(&output.name) == Some(&output) {
                continue;
            }
            let mut windows = self.windows.values();
            if let Some(Native { edge, .. }) = windows.find(|w| w.edge.monitor == monitor) {
                edge.window.set_outer_position(position(&output));
                let _immediate = edge.window.request_inner_size(size(&output));
            } else {
                self.open(event_loop, monitor, &output)?;
            }
            self.stage.set_output(output);
        }
        let held = |native: &Native| {
            OwnWindow::of(&*native.edge.window).is_some_and(OwnWindow::holds_pointer)
        };
        if self.stage.holds() && !self.windows.values().any(held) {
            self.stage.let_go();
        }
        Ok(())
    }

    fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        monitor: MonitorHandle,
        output: &Output,
    ) -> Result<()> {
        let direct_composition = wgpu::Dx12SwapchainKind::DxgiFromVisual.with_env()
            == wgpu::Dx12SwapchainKind::DxgiFromVisual;
        let attributes = Window::default_attributes()
            .with_title("ene-client-avatar")
            .with_inner_size(size(output))
            .with_position(position(output))
            .with_active(false)
            .with_transparent(true)
            // The composition visual supplies the pixels for this window.
            .with_no_redirection_bitmap(direct_composition)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_decorations(false)
            .with_skip_taskbar(true)
            .with_resizable(false);
        let window = Arc::new(event_loop.create_window(attributes)?);
        let native = Native {
            output: output.name.clone(),
            target: self.target(&window)?,
            cursor: None,
            edge: Edge {
                window: window.clone(),
                monitor,
                touchable: None,
            },
        };
        self.windows.insert(window.id(), native);
        Ok(())
    }
}

impl Native {
    /// Takes the pointer where it is over a character and lets it through
    /// elsewhere. A window it goes through hears nothing of it, so this looks
    /// for it.
    pub(super) fn take_pointer(&mut self, stage: &Stage) {
        let Some(output) = stage.output(&self.output) else {
            return;
        };
        let touchable = cursor_position()
            .is_some_and(|point| stage.touchable(&self.output, output.logical_position(point)));
        let edge = &mut self.edge;
        if edge.touchable != Some(touchable) && edge.window.set_cursor_hittest(touchable).is_ok() {
            edge.touchable = Some(touchable);
            // winit has just styled it anew.
            if let Some(window) = OwnWindow::of(&*edge.window) {
                window.stay_passive();
            }
        }
    }
}

fn output(monitor: &MonitorHandle) -> Output {
    let (position, size) = (monitor.position(), monitor.size());
    Output {
        name: monitor.name().unwrap_or_default(),
        origin: Vec2::new(position.x as f32, position.y as f32),
        size: Vec2::new(size.width as f32, size.height as f32),
        avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
        units_per_logical_pixel: monitor.scale_factor() as f32,
        buffer_scale: 1.,
    }
}

fn size(output: &Output) -> PhysicalSize<u32> {
    PhysicalSize::new(output.size.x as u32, output.size.y as u32)
}

fn position(output: &Output) -> PhysicalPosition<i32> {
    PhysicalPosition::new(output.origin.x as i32, output.origin.y as i32)
}

pub(super) fn cursor_position() -> Option<Vec2> {
    let (x, y) = ene_platform_os::cursor_position()?;
    Some(Vec2::new(x as f32, y as f32))
}
