//! Winit owns the platform event loop for the lifetime of the overlay thread.
//! Each run owns its Bevy world, native windows, and GPU surfaces.

use crate::{control::Control, desktop::Output};
use anyhow::Result;
use bevy::{
    app::AppExit,
    input::{ButtonState, mouse::MouseButtonInput},
    prelude::*,
    window::{
        CursorMoved, CursorOptions, FileDragAndDrop, RawHandleWrapper, WindowEvent, WindowPosition,
        WindowWrapper,
    },
};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    time::Instant,
};
use winit::{
    application::ApplicationHandler,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, MouseButton as NativeButton, WindowEvent as NativeEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    platform::run_on_demand::EventLoopExtRunOnDemand,
    window::{Window as NativeWindow, WindowAttributes, WindowId},
};

pub(crate) fn run(mut app: App, slot: &mut Option<EventLoop<()>>) -> Result<AppExit> {
    let event_loop = event_loop(slot)?;
    crate::finish_plugins(&mut app);
    let mut run = Run {
        #[cfg(windows)]
        monitors: bevy::ecs::system::SystemState::new(app.world_mut()),
        app,
        windows: HashMap::new(),
        deadline: Instant::now(),
        exit: AppExit::Success,
    };
    event_loop.run_app_on_demand(&mut run)?;
    Ok(run.exit)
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
    // The render world releases its handles before the native windows are dropped.
    app: App,
    windows: HashMap<WindowId, OverlayWindow>,
    deadline: Instant,
    exit: AppExit,
    #[cfg(windows)]
    monitors: bevy::ecs::system::SystemState<bevy_winit::CreateMonitorParams<'static, 'static>>,
}

impl ApplicationHandler for Run {
    fn resumed(&mut self, _: &ActiveEventLoop) {
        self.deadline = Instant::now();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: NativeEvent) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        let entity = window.entity;
        match event {
            NativeEvent::CloseRequested | NativeEvent::Destroyed => event_loop.exit(),
            NativeEvent::Resized(size) => self.resize(entity, size),
            NativeEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(mut window) = self.app.world_mut().get_mut::<Window>(entity) {
                    window.resolution.set_scale_factor(scale_factor as f32);
                }
            }
            event => {
                if let Some(event) = pointer_event(entity, window.native.scale_factor(), event) {
                    self.app.world_mut().write_message(event);
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if Instant::now() >= self.deadline {
            // Let run_on_demand unwind its platform state through exit(), even
            // if a system or a GPU driver callback unwinds during the frame.
            let updated = catch_unwind(AssertUnwindSafe(|| self.frame(event_loop)));
            match updated {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "native overlay frame failed");
                    self.exit = AppExit::error();
                    event_loop.exit();
                }
                Err(_) => {
                    tracing::warn!("native overlay frame panicked");
                    self.exit = AppExit::error();
                    event_loop.exit();
                }
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline));
    }
}

impl Run {
    fn frame(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        #[cfg(windows)]
        {
            let world = self.app.world_mut();
            bevy_winit::create_monitors(event_loop, self.monitors.get_mut(world)?);
            self.monitors.apply(world);
        }
        self.app.update();
        if let Some(exit) = self.app.should_exit() {
            self.exit = exit;
            event_loop.exit();
            return Ok(());
        }
        self.sync_windows(event_loop)?;
        self.deadline = Instant::now() + self.app.world().resource::<Control>().rate.interval();
        Ok(())
    }

    fn resize(&mut self, entity: Entity, size: PhysicalSize<u32>) {
        if let Some(mut window) = self.app.world_mut().get_mut::<Window>(entity) {
            window
                .resolution
                .set_physical_resolution(size.width, size.height);
        }
    }

    fn sync_windows(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let world = self.app.world_mut();
        self.windows
            .retain(|_, window| world.get::<Window>(window.entity).is_some());
        let mut query = world.query_filtered::<(Entity, &Window, &CursorOptions), With<Output>>();
        let mut created = Vec::new();
        for (entity, config, cursor) in query.iter(world) {
            if let Some(window) = self
                .windows
                .values_mut()
                .find(|window| window.entity == entity)
            {
                window.sync(config, cursor);
            } else {
                let window = OverlayWindow::new(event_loop, entity, config, cursor)?;
                created.push((entity, window.handle.clone()));
                self.windows.insert(window.native.id(), window);
            }
        }
        for (entity, handle) in created {
            world.entity_mut(entity).insert(handle);
        }
        Ok(())
    }
}

struct OverlayWindow {
    entity: Entity,
    native: WindowWrapper<NativeWindow>,
    handle: RawHandleWrapper,
    #[cfg(windows)]
    geometry: (WindowPosition, PhysicalSize<u32>),
    #[cfg(windows)]
    hit_test: Option<bool>,
}

impl OverlayWindow {
    fn new(
        event_loop: &ActiveEventLoop,
        entity: Entity,
        config: &Window,
        cursor: &CursorOptions,
    ) -> Result<Self> {
        let native = WindowWrapper::new(event_loop.create_window(attributes(config))?);
        let handle = RawHandleWrapper::new(&native)?;
        let mut window = Self {
            entity,
            native,
            handle,
            #[cfg(windows)]
            geometry: (config.position, size(config)),
            #[cfg(windows)]
            hit_test: None,
        };
        window.sync(config, cursor);
        Ok(window)
    }

    fn sync(&mut self, _config: &Window, _cursor: &CursorOptions) {
        #[cfg(windows)]
        {
            let geometry = (_config.position, size(_config));
            if self.geometry != geometry {
                if let Some(position) = position(geometry.0) {
                    self.native.set_outer_position(position);
                }
                let _immediate = self.native.request_inner_size(geometry.1);
                self.geometry = geometry;
            }
            if self.hit_test != Some(_cursor.hit_test) {
                if self.native.set_cursor_hittest(_cursor.hit_test).is_ok() {
                    self.hit_test = Some(_cursor.hit_test);
                }
                super::windows::non_activating(&self.handle);
            }
        }
    }
}

fn size(window: &Window) -> PhysicalSize<u32> {
    PhysicalSize::new(window.physical_width(), window.physical_height())
}

fn position(position: WindowPosition) -> Option<PhysicalPosition<i32>> {
    match position {
        WindowPosition::At(position) => Some(PhysicalPosition::new(position.x, position.y)),
        _ => None,
    }
}

fn attributes(config: &Window) -> WindowAttributes {
    use bevy::window::WindowLevel;
    let level = match config.window_level {
        WindowLevel::AlwaysOnTop => winit::window::WindowLevel::AlwaysOnTop,
        WindowLevel::AlwaysOnBottom => winit::window::WindowLevel::AlwaysOnBottom,
        WindowLevel::Normal => winit::window::WindowLevel::Normal,
    };
    let mut attrs = NativeWindow::default_attributes()
        .with_title(&config.title)
        .with_inner_size(size(config))
        .with_active(config.focused)
        .with_window_level(level)
        .with_resizable(config.resizable)
        .with_decorations(config.decorations)
        .with_transparent(config.transparent);
    if let Some(position) = position(config.position) {
        attrs = attrs.with_position(position);
    }
    #[cfg(windows)]
    let attrs = {
        use winit::platform::windows::WindowAttributesExtWindows as _;
        attrs.with_skip_taskbar(config.skip_taskbar)
    };
    #[cfg(target_os = "linux")]
    let attrs = {
        use winit::platform::wayland::WindowAttributesExtWayland as _;
        attrs.with_name("ene-client-avatar", "")
    };
    attrs
}

fn pointer_event(entity: Entity, scale: f64, event: NativeEvent) -> Option<WindowEvent> {
    Some(match event {
        NativeEvent::CursorMoved { position, .. } => {
            let position = position.to_logical::<f32>(scale);
            CursorMoved {
                window: entity,
                position: Vec2::new(position.x, position.y),
                delta: None,
            }
            .into()
        }
        NativeEvent::MouseInput { state, button, .. } => {
            let button = match button {
                NativeButton::Left => MouseButton::Left,
                NativeButton::Right => MouseButton::Right,
                _ => return None,
            };
            let state = match state {
                ElementState::Pressed => ButtonState::Pressed,
                ElementState::Released => ButtonState::Released,
            };
            MouseButtonInput {
                window: entity,
                button,
                state,
            }
            .into()
        }
        NativeEvent::DroppedFile(path_buf) => FileDragAndDrop::DroppedFile {
            window: entity,
            path_buf,
        }
        .into(),
        _ => return None,
    })
}
