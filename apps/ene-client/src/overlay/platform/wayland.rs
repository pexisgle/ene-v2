//! One transparent layer-shell surface per Wayland output.

use crate::overlay::{
    control::Control,
    desktop::{Action, Input, Output},
    shell::{wayland::LayerShell, wayland_events::WaylandEvents},
};
use anyhow::{Result, anyhow};
use ene_vrm_wgpu::gpu::{self, Graphics, Target};
use exwlshellev::{
    ExWlGlobalShellState, ExWlShellBroadcast, ExWlShellEvent, ExWlShellHandler, ExWlShellState,
    HaveIdEventContext, NoIdEventContext, RefreshEventContext, RefreshRequest,
    calloop::channel::{Channel, Event},
    id::Id,
    reexport::wayland_client::{ButtonState, WEnum},
};
use glam::{IVec2, Vec2};
use std::{collections::HashMap, sync::mpsc::SyncSender, time::Instant};

type State = ExWlGlobalShellState<()>;

pub(crate) fn run(scene: Control, shell: LayerShell, wake: Channel<()>) -> Result<()> {
    let (failure, failed) = std::sync::mpsc::sync_channel(1);
    let renderer = Renderer {
        scene,
        instance: gpu::instance(),
        gpu: None,
        windows: HashMap::new(),
        cursor: Vec2::ZERO,
        events: shell.events,
        deadline: Instant::now(),
        next_key: 0,
        wake: Some(wake),
        failure,
    };
    renderer.scene.ready()?;
    shell
        .state
        .attach(renderer)
        .and_then(exwlshellev::ExWlEventLoop::run)
        .map_err(|error| anyhow!("{error}"))?;
    failed.try_recv().map_or(Ok(()), Err)
}

struct Renderer {
    scene: Control,
    windows: HashMap<Id, Layer>,
    gpu: Option<Graphics>,
    instance: wgpu::Instance,
    cursor: Vec2,
    events: Option<WaylandEvents>,
    deadline: Instant,
    next_key: u64,
    /// Registered with the event loop on its first dispatch.
    wake: Option<Channel<()>>,
    failure: SyncSender<anyhow::Error>,
}

struct Layer {
    key: u64,
    target: Target,
    geometry: (u32, u32, f64),
    region: Option<Vec<(IVec2, IVec2)>>,
}

impl ExWlShellHandler for Renderer {
    type Ret = ();

    fn on_window_event(&mut self, mut context: HaveIdEventContext<Self>, event: ExWlShellEvent) {
        let id = context.id();
        if matches!(event, ExWlShellEvent::Closed) {
            if let Some(layer) = self.windows.remove(&id) {
                self.scene.remove_output(layer.key);
            }
            self.deadline = Instant::now();
            return;
        }
        if !self.windows.contains_key(&id) {
            let opened = self.open_surface(context.global_state_ref(), context.shell_state());
            if let Err(error) = opened {
                self.fail(context.global_state_mut(), error);
                return;
            }
            self.deadline = Instant::now();
        }
        if let Some(layer) = self.windows.get(&id) {
            let available = context
                .global_state_ref()
                .get_pointers_iter()
                .next()
                .is_some();
            self.route_input(layer.key, &event, available);
        }
    }

    fn on_broadcast(&mut self, mut context: NoIdEventContext<Self>, event: ExWlShellBroadcast) {
        if let ExWlShellBroadcast::OutputAdded(_)
        | ExWlShellBroadcast::OutputUpdated(_)
        | ExWlShellBroadcast::OutputRemoved(_) = event
        {
            self.deadline = Instant::now();
            context
                .global_state_mut()
                .request_refresh_all(RefreshRequest::NextFrame);
        }
    }

    fn on_refresh(&mut self, mut context: RefreshEventContext<Self>) {
        let id = context.id();
        if !self.windows.contains_key(&id) {
            let opened = self.open_surface(context.global_state_ref(), context.shell_state());
            if let Err(error) = opened {
                self.fail(context.global_state_mut(), error);
                return;
            }
            self.deadline = Instant::now();
        }
        // Taking the refresh cleared this surface's request, and the frame
        // clock lives on these requests.
        context
            .global_state_mut()
            .request_refresh(id, RefreshRequest::At(self.deadline));
    }

    fn on_normal_dispatch(&mut self, mut context: NoIdEventContext<Self>) {
        if let Some(wake) = self.wake.take() {
            let registered = context
                .loop_handle()
                // A closed channel also wakes the scene, which then finds its
                // command stream gone.
                .insert_source(wake, |_: Event<()>, (), event_loop| {
                    event_loop.window_context().deadline = Instant::now();
                });
            if let Err(error) = registered {
                self.fail(
                    context.global_state_mut(),
                    anyhow!("overlay wake source: {error}"),
                );
                return;
            }
        }
        let state = context.global_state_mut();
        if state.get_pointers_iter().next().is_none() {
            self.scene.cancel_pointer();
        }
        if Instant::now() >= self.deadline {
            match self.frame(state) {
                Ok(true) => {}
                Ok(false) => {
                    state.exit();
                    return;
                }
                Err(error) => {
                    self.fail(state, error);
                    return;
                }
            }
        }
        // A surface without a size never takes its refresh, so it would keep
        // a past deadline and spin the loop.
        let ready: Vec<_> = state
            .get_unit_iter()
            .filter(|unit| {
                let size = unit.physical_size();
                size.width > 0 && size.height > 0
            })
            .map(ExWlShellState::id)
            .collect();
        for id in ready {
            state.request_refresh(id, RefreshRequest::At(self.deadline));
        }
    }
}

impl Renderer {
    fn fail(&self, state: &mut State, error: anyhow::Error) {
        let _closed = self.failure.try_send(error);
        state.exit();
    }

    fn open_surface(&mut self, state: &State, unit: &ExWlShellState<()>) -> Result<()> {
        let id = unit.id();
        let size = unit.physical_size();
        let (width, height) = (size.width, size.height);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let Some(info) = state.get_output_info(id) else {
            return Ok(());
        };
        let Some((x, y)) = info.logical_position else {
            return Ok(());
        };
        let Some(name) = info.name.filter(|name| !name.is_empty()) else {
            return Ok(());
        };
        let key = self.next_key;
        self.next_key += 1;
        let output = Output {
            key,
            name,
            origin: Vec2::new(x as f32, y as f32),
            size: Vec2::new(width as f32, height as f32),
            // Unplaced xdg_toplevels can open at the center of this output.
            avatar_anchor: Vec2::new(0.83, 0.8),
            units_per_logical_pixel: 1.,
            buffer_scale: surface_scale(unit, width, height),
        };
        let surface = self.instance.create_surface(unit.gen_wrapper())?;
        let gpu = match &mut self.gpu {
            Some(gpu) => gpu,
            slot => slot.insert(Graphics::open(&self.instance, Some(&surface))?),
        };
        let target = Target::new(gpu, surface)?;
        tracing::debug!(width, height, "Wayland overlay surface created");
        self.scene.set_output(output);
        self.windows.insert(
            id,
            Layer {
                key,
                target,
                geometry: (width, height, unit.scale_float()),
                region: None,
            },
        );
        Ok(())
    }

    fn route_input(&mut self, window: u64, event: &ExWlShellEvent, available: bool) {
        if !available || matches!(event, ExWlShellEvent::Unfocus) {
            self.scene.cancel_pointer();
            return;
        }
        let action = match event {
            ExWlShellEvent::MouseEnter {
                surface_x,
                surface_y,
                ..
            }
            | ExWlShellEvent::MouseMotion {
                surface_x,
                surface_y,
                ..
            } => {
                self.cursor = Vec2::new(*surface_x as f32, *surface_y as f32);
                Action::Move
            }
            ExWlShellEvent::MouseButton { button, state, .. } => {
                let pressed = *state == WEnum::Value(ButtonState::Pressed);
                match (button, pressed) {
                    (0x110, true) => Action::Press,
                    (0x110, false) => Action::Release,
                    (0x111, true) => Action::MenuPress,
                    (0x111, false) => Action::MenuRelease,
                    _ => return,
                }
            }
            _ => return,
        };
        self.scene.input(Input {
            window,
            local: self.cursor,
            action,
        });
    }

    fn frame(&mut self, state: &State) -> Result<bool> {
        let started = Instant::now();
        self.sync_outputs(state);
        self.poll_events(state);
        if let Some(gpu) = &self.gpu {
            gpu.available()?;
        }
        let Some(active) = self.scene.tick(started, self.gpu.as_ref())? else {
            return Ok(false);
        };
        self.commit_regions(state);
        if let Some(gpu) = &self.gpu {
            for layer in self.windows.values_mut() {
                if let Some(output) = self
                    .scene
                    .outputs
                    .iter()
                    .find(|output| output.key == layer.key)
                {
                    layer.target.render(
                        gpu,
                        output,
                        &self.scene.characters,
                        active,
                        self.scene.time,
                    )?;
                }
            }
        }
        self.deadline = started + self.scene.rate.interval();
        Ok(true)
    }

    fn sync_outputs(&mut self, state: &State) {
        self.windows.retain(|id, layer| {
            let Some(unit) = state.shell_state(*id) else {
                self.scene.remove_output(layer.key);
                return false;
            };
            let Some(output) = self
                .scene
                .outputs
                .iter_mut()
                .find(|output| output.key == layer.key)
            else {
                return false;
            };
            if let Some(info) = state.get_output_info(*id) {
                if let Some((x, y)) = info.logical_position {
                    output.origin = Vec2::new(x as f32, y as f32);
                }
                if let Some(name) = info.name.filter(|name| !name.is_empty()) {
                    output.name = name;
                }
            }
            let size = unit.physical_size();
            let (width, height) = (size.width, size.height);
            let geometry = (width, height, unit.scale_float());
            if layer.geometry != geometry && width > 0 && height > 0 {
                output.size = Vec2::new(width as f32, height as f32);
                output.buffer_scale = surface_scale(unit, width, height);
                layer.geometry = geometry;
                layer.region = None;
            }
            true
        });
    }

    fn poll_events(&mut self, state: &State) {
        let Some(events) = self.events.as_mut() else {
            return;
        };
        let result = match events.poll() {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "Wayland file-drop dispatch stopped");
                self.events = None;
                self.scene.obscured = false;
                return;
            }
        };
        self.scene.obscured = events.fullscreen();
        let Some(drop) = result else {
            return;
        };
        if let Some(window) = self.windows.iter().find_map(|(&id, layer)| {
            let unit = state.shell_state(id)?;
            (unit.get_wlsurface() == &drop.surface).then_some(layer.key)
        }) {
            self.scene.input(Input {
                window,
                local: Vec2::from_array(drop.position.map(|coordinate| coordinate as f32)),
                action: Action::Files(drop.paths),
            });
        }
    }

    fn commit_regions(&mut self, state: &State) {
        let (compositor, queue) = (state.wl_compositor(), state.qh());
        for (&id, layer) in &mut self.windows {
            let Some(unit) = state.shell_state(id) else {
                continue;
            };
            let next: Vec<_> = self
                .scene
                .regions
                .get(&layer.key)
                .into_iter()
                .flat_map(|regions| &regions.0)
                .map(|(_, rect)| (rect.min.floor().as_ivec2(), rect.max.ceil().as_ivec2()))
                .collect();
            if layer.region.as_ref() != Some(&next) {
                let region = compositor.create_region(queue, ());
                for &(min, max) in &next {
                    region.add(min.x, min.y, max.x - min.x, max.y - min.y);
                }
                let surface = unit.get_wlsurface();
                surface.set_input_region(Some(&region));
                region.destroy();
                surface.commit();
                layer.region = Some(next);
            }
        }
    }
}

fn surface_scale(unit: &ExWlShellState<()>, width: u32, height: u32) -> f32 {
    let scale = unit.scale_float();
    if unit
        .try_set_viewport_destination(width as i32, height as i32)
        .is_some()
    {
        return scale as f32;
    }
    unit.get_wlsurface().set_buffer_scale(scale.ceil() as i32);
    scale.ceil() as f32
}
