//! Winit keeps the event loop alive across overlay scene restarts.

#[cfg(windows)]
mod windows;

use crate::overlay::{
    NativeWake,
    control::Control,
    desktop::{Action, Input, Output},
};
use anyhow::Result;
use ene_vrm_wgpu::gpu::{self, Graphics, Target};
use glam::Vec2;
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Instant,
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::run_on_demand::EventLoopExtRunOnDemand,
    window::{Window, WindowId},
};

pub(crate) fn run(
    scene: Control,
    slot: &mut Option<EventLoop<()>>,
    wake: &NativeWake,
) -> Result<()> {
    let event_loop = event_loop(slot)?;
    wake.set(event_loop.create_proxy());
    let mut run = Run {
        scene,
        instance: gpu::instance(),
        gpu: None,
        windows: HashMap::new(),
        next_key: 0,
        deadline: Instant::now(),
        error: None,
        #[cfg(windows)]
        monitors: Vec::new(),
        #[cfg(windows)]
        last_sync: None,
    };
    run.scene.ready()?;
    event_loop.run_app_on_demand(&mut run)?;
    run.error.map_or(Ok(()), Err)
}

fn event_loop(slot: &mut Option<EventLoop<()>>) -> Result<&mut EventLoop<()>> {
    if let Some(event_loop) = slot {
        return Ok(event_loop);
    }
    let mut builder = EventLoop::builder();
    #[cfg(windows)]
    winit::platform::windows::EventLoopBuilderExtWindows::with_any_thread(&mut builder, true);
    #[cfg(target_os = "linux")]
    {
        use winit::platform::wayland::EventLoopBuilderExtWayland as _;
        builder.with_any_thread(true).with_wayland();
    }
    Ok(slot.insert(builder.build()?))
}

struct Run {
    scene: Control,
    windows: HashMap<WindowId, Native>,
    gpu: Option<Graphics>,
    instance: wgpu::Instance,
    deadline: Instant,
    error: Option<anyhow::Error>,
    next_key: u64,
    #[cfg(windows)]
    monitors: Vec<winit::monitor::MonitorHandle>,
    #[cfg(windows)]
    last_sync: Option<Instant>,
}

struct Native {
    target: Target,
    #[cfg(windows)]
    window: Arc<Window>,
    output: Output,
    cursor: Option<Vec2>,
    #[cfg(windows)]
    hit_test: Option<bool>,
    #[cfg(windows)]
    monitor: winit::monitor::MonitorHandle,
}

impl ApplicationHandler for Run {
    fn resumed(&mut self, _: &ActiveEventLoop) {
        self.deadline = Instant::now();
    }

    fn user_event(&mut self, _: &ActiveEventLoop, (): ()) {
        self.deadline = Instant::now();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => return event_loop.exit(),
            WindowEvent::Destroyed => {
                // A single monitor destroys and recreates its window while the
                // composition surface resets. The next monitor sync reopens it.
                if let Some(window) = self.windows.remove(&id) {
                    self.scene.remove_output(window.output.key);
                }
                self.deadline = Instant::now();
                return;
            }
            _ => {}
        }
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        match event {
            WindowEvent::Resized(size) => {
                window.resize(size);
                self.scene.set_output(window.output.clone());
                self.deadline = Instant::now();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                window.output.units_per_logical_pixel = scale_factor as f32;
                window.cursor = None;
                self.scene.set_output(window.output.clone());
                self.deadline = Instant::now();
            }
            WindowEvent::Focused(false) => self.scene.cancel_pointer(),
            event => {
                if let Some(input) = window.input(event) {
                    self.scene.input(input);
                    // Pull a paused overlay out of its topology polling interval.
                    if self.scene.rate.fps() == 0 {
                        self.deadline = Instant::now();
                    }
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if Instant::now() >= self.deadline {
            // Exit normally so the same event loop can restart a failed scene.
            let result = catch_unwind(AssertUnwindSafe(|| self.frame(event_loop)));
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some(anyhow::anyhow!("native avatar frame panicked")),
            };
            if let Some(error) = error {
                self.error = Some(error);
                event_loop.exit();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline));
    }
}

impl Run {
    fn frame(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let now = Instant::now();
        #[cfg(windows)]
        self.sync_monitors(event_loop, now)?;
        #[cfg(target_os = "linux")]
        if self.windows.is_empty() {
            self.open_toplevel(event_loop)?;
        }
        #[cfg(windows)]
        self.sync_capture();
        let gpu = self.gpu.as_ref();
        if let Some(gpu) = gpu {
            gpu.available()?;
        }
        let Some(active) = self.scene.tick(now, gpu)? else {
            event_loop.exit();
            return Ok(());
        };
        for window in self.windows.values_mut() {
            #[cfg(windows)]
            window.sync_input(&self.scene);
            if let Some(gpu) = gpu {
                window.target.render(
                    gpu,
                    &window.output,
                    &self.scene.characters,
                    active,
                    self.scene.time,
                )?;
            }
        }
        self.deadline = now + self.scene.rate.interval();
        Ok(())
    }

    fn target(&mut self, window: &Arc<Window>) -> Result<Target> {
        let surface = self.instance.create_surface(window.clone())?;
        if self.gpu.is_none() {
            self.gpu = Some(Graphics::open(&self.instance, Some(&surface))?);
        }
        Target::new(
            self.gpu
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("avatar GPU unavailable"))?,
            surface,
        )
    }

    #[cfg(target_os = "linux")]
    fn open_toplevel(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        use winit::platform::wayland::WindowAttributesExtWayland as _;
        let window = Arc::new(
            event_loop.create_window(
                Window::default_attributes()
                    .with_title("ene-client-avatar")
                    .with_name("ene-client-avatar", "")
                    .with_inner_size(PhysicalSize::new(480, 640))
                    .with_decorations(false)
                    .with_transparent(true),
            )?,
        );
        let size = window.inner_size();
        let output = Output {
            key: self.next_key,
            name: "Wayland".into(),
            origin: Vec2::ZERO,
            size: Vec2::new(size.width as f32, size.height as f32),
            avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
            units_per_logical_pixel: window.scale_factor() as f32,
            buffer_scale: 1.,
        };
        self.next_key += 1;
        let target = self.target(&window)?;
        self.scene.set_output(output.clone());
        self.windows.insert(
            window.id(),
            Native {
                target,
                output,
                cursor: None,
            },
        );
        Ok(())
    }
}

impl Native {
    fn resize(&mut self, size: PhysicalSize<u32>) {
        self.output.size = Vec2::new(size.width as f32, size.height as f32);
    }

    fn input(&mut self, event: WindowEvent) -> Option<Input> {
        let action = match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(
                    Vec2::new(position.x as f32, position.y as f32)
                        / self.output.units_per_logical_pixel,
                );
                Action::Move
            }
            WindowEvent::MouseInput { state, button, .. } => match (state, button) {
                (ElementState::Pressed, MouseButton::Left) => Action::Press,
                (ElementState::Released, MouseButton::Left) => Action::Release,
                (ElementState::Pressed, MouseButton::Right) => Action::MenuPress,
                (ElementState::Released, MouseButton::Right) => Action::MenuRelease,
                _ => return None,
            },
            WindowEvent::DroppedFile(path) => Action::Files(vec![path]),
            _ => return None,
        };
        #[cfg(windows)]
        let fallback =
            || windows::cursor_position().map(|point| self.output.logical_position(point));
        #[cfg(not(windows))]
        let fallback = || None;
        Some(Input {
            window: self.output.key,
            local: self.cursor.or_else(fallback)?,
            action,
        })
    }
}
