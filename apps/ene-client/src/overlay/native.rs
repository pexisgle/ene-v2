//! The windows characters are drawn in: one over each monitor on Windows, and a
//! plain one where Wayland has no layer shell.

#[cfg(windows)]
mod windows;

use super::stage::{Input, Stage};
use anyhow::{Result, anyhow};
use ene_vrm_wgpu::{
    Output,
    gpu::{self, Graphics, Target},
};
use glam::Vec2;
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Instant,
};
#[cfg(target_os = "linux")]
use winit::dpi::PhysicalSize;
use winit::{
    application::ApplicationHandler,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::run_on_demand::EventLoopExtRunOnDemand as _,
    window::{Window, WindowId},
};

/// Draws `stage` until it stops. The event loop in `slot` serves every scene,
/// because winit lets a process have only one.
pub(super) fn run(stage: Stage, slot: &mut Option<EventLoop<()>>) -> Result<()> {
    let event_loop = match slot {
        Some(event_loop) => event_loop,
        None => slot.insert(event_loop()?),
    };
    let mut run = Run {
        stage,
        instance: gpu::instance(),
        gpu: None,
        windows: HashMap::new(),
        due: Instant::now(),
        error: None,
        #[cfg(windows)]
        monitors: windows::Monitors::default(),
    };
    event_loop.run_app_on_demand(&mut run)?;
    run.error.map_or(Ok(()), Err)
}

fn event_loop() -> Result<EventLoop<()>> {
    let mut builder = EventLoop::builder();
    #[cfg(windows)]
    winit::platform::windows::EventLoopBuilderExtWindows::with_any_thread(&mut builder, true);
    #[cfg(target_os = "linux")]
    {
        use winit::platform::wayland::EventLoopBuilderExtWayland as _;
        builder.with_any_thread(true).with_wayland();
    }
    Ok(builder.build()?)
}

struct Run {
    stage: Stage,
    windows: HashMap<WindowId, Native>,
    gpu: Option<Graphics>,
    instance: wgpu::Instance,
    /// When the next frame is due.
    due: Instant,
    error: Option<anyhow::Error>,
    #[cfg(windows)]
    monitors: windows::Monitors,
}

struct Native {
    /// The name of the output it covers.
    output: String,
    target: Target,
    /// Where the pointer was last, in logical pixels.
    cursor: Option<Vec2>,
    #[cfg(windows)]
    edge: windows::Edge,
}

impl ApplicationHandler for Run {
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        let mut outputs = self.stage.outputs.iter_mut();
        let Some(output) = outputs.find(|output| output.name == window.output) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            // A monitor that is set up again takes its window with it. The next
            // frame opens another one.
            WindowEvent::Destroyed => {
                self.stage.remove_output(&window.output);
                self.windows.remove(&id);
            }
            WindowEvent::Resized(size) => {
                output.size = Vec2::new(size.width as f32, size.height as f32);
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                output.units_per_logical_pixel = scale_factor as f32;
                window.cursor = None;
            }
            WindowEvent::Focused(false) => self.stage.let_go(),
            event => {
                if let Some((at, input)) = window.input(output, event) {
                    self.stage.input(&window.output, at, input);
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.stage.stopped() {
            return event_loop.exit();
        }
        if Instant::now() >= self.due {
            // A panic must not unwind through the event loop, which the next
            // scene uses again.
            let frame = catch_unwind(AssertUnwindSafe(|| self.frame(event_loop)));
            if let Err(error) = frame.unwrap_or_else(|_| Err(anyhow!("a frame panicked"))) {
                self.error = Some(error);
                return event_loop.exit();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.due));
    }
}

impl Run {
    fn frame(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let now = Instant::now();
        self.sync(event_loop, now)?;
        if let Some(gpu) = &self.gpu {
            gpu.available()?;
        }
        self.stage.tick(now, self.gpu.as_ref());
        for window in self.windows.values_mut() {
            #[cfg(windows)]
            window.take_pointer(&self.stage);
            if let Some(gpu) = &self.gpu
                && let Some(output) = self.stage.output(&window.output)
            {
                let characters = self.stage.characters();
                window
                    .target
                    .render(gpu, output, characters, self.stage.time)?;
            }
        }
        self.due = now + self.stage.interval();
        Ok(())
    }

    fn target(&mut self, window: &Arc<Window>) -> Result<Target> {
        let surface = self.instance.create_surface(window.clone())?;
        let gpu = match &mut self.gpu {
            Some(gpu) => gpu,
            slot => slot.insert(Graphics::open(&self.instance, Some(&surface))?),
        };
        Target::new(gpu, surface)
    }

    /// Opens the one window, which the compositor places.
    #[cfg(target_os = "linux")]
    fn sync(&mut self, event_loop: &ActiveEventLoop, _: Instant) -> Result<()> {
        use winit::platform::wayland::WindowAttributesExtWayland as _;
        if !self.windows.is_empty() {
            return Ok(());
        }
        let attributes = Window::default_attributes()
            .with_title("ene-client-avatar")
            .with_name("ene-client-avatar", "")
            .with_inner_size(PhysicalSize::new(480, 640))
            .with_decorations(false)
            .with_transparent(true);
        let window = Arc::new(event_loop.create_window(attributes)?);
        let target = self.target(&window)?;
        let size = window.inner_size();
        let output = Output {
            name: "Wayland".into(),
            origin: Vec2::ZERO,
            size: Vec2::new(size.width as f32, size.height as f32),
            avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
            units_per_logical_pixel: window.scale_factor() as f32,
            buffer_scale: 1.,
        };
        let native = Native {
            output: output.name.clone(),
            target,
            cursor: None,
        };
        self.stage.set_output(output);
        self.windows.insert(window.id(), native);
        Ok(())
    }
}

impl Native {
    /// What the pointer did and where, in logical pixels of `output`.
    fn input(&mut self, output: &Output, event: WindowEvent) -> Option<(Vec2, Input)> {
        let input = match event {
            WindowEvent::CursorMoved { position, .. } => {
                let position = Vec2::new(position.x as f32, position.y as f32);
                self.cursor = Some(position / output.units_per_logical_pixel);
                Input::Move
            }
            WindowEvent::MouseInput { state, button, .. } => match (state, button) {
                (ElementState::Pressed, MouseButton::Left) => Input::Press,
                (ElementState::Released, MouseButton::Left) => Input::Release,
                (ElementState::Pressed, MouseButton::Right) => Input::MenuPress,
                (ElementState::Released, MouseButton::Right) => Input::MenuRelease,
                _ => return None,
            },
            WindowEvent::DroppedFile(path) => {
                // Nothing says where the pointer is while it drags a file.
                #[cfg(windows)]
                if let Some(point) = windows::cursor_position() {
                    self.cursor = Some(output.logical_position(point));
                }
                Input::Files(vec![path])
            }
            _ => return None,
        };
        Some((self.cursor?, input))
    }
}
