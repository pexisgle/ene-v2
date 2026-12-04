//! One transparent layer-shell surface per Wayland output.

use crate::overlay::{
    control::Control,
    desktop::{Action, Input, Output},
    shell::{wayland::LayerShell, wayland_events::WaylandEvents},
};
use anyhow::{Result, anyhow};
use ene_vrm_wgpu::gpu::{self, Graphics, Target};
use exwlshellev::{
    DispatchMessage, ExWlShellEvent, RefreshRequest, ReturnData, WindowState, WindowStateUnit,
    id::Id,
    reexport::wayland_client::{ButtonState, QueueHandle, WEnum, WlCompositor},
};
use glam::{IVec2, Vec2};
use std::{collections::HashMap, time::Instant};

pub(crate) fn run(
    scene: Control,
    shell: LayerShell,
    wake: exwlshellev::calloop::channel::Channel<()>,
) -> Result<()> {
    let (failure, failed) = std::sync::mpsc::sync_channel(1);
    let mut renderer = Renderer {
        scene,
        instance: gpu::instance(),
        gpu: None,
        windows: HashMap::new(),
        compositor: None,
        cursor: Vec2::ZERO,
        events: shell.events,
        deadline: Instant::now(),
        next_key: 0,
    };
    renderer.scene.ready()?;
    shell
        .state
        .running_with_proxy(wake, move |event, state, id| {
            match renderer.handle(&event, state, id) {
                Ok(reply) => reply,
                Err(error) => {
                    let _closed = failure.try_send(error);
                    ReturnData::RequestExit
                }
            }
        })
        .map_err(|error| anyhow!("{error}"))?;
    failed.try_recv().map_or(Ok(()), Err)
}

struct Renderer {
    scene: Control,
    windows: HashMap<Id, Layer>,
    gpu: Option<Graphics>,
    instance: wgpu::Instance,
    compositor: Option<(WlCompositor, QueueHandle<WindowState<()>>)>,
    cursor: Vec2,
    events: Option<WaylandEvents>,
    deadline: Instant,
    next_key: u64,
}

struct Layer {
    key: u64,
    target: Target,
    geometry: (u32, u32, f64),
    region: Option<Vec<(IVec2, IVec2)>>,
}

impl Renderer {
    fn handle(
        &mut self,
        event: &ExWlShellEvent<(), ()>,
        state: &mut WindowState<()>,
        id: Option<Id>,
    ) -> Result<ReturnData<()>> {
        match event {
            ExWlShellEvent::InitRequest => return Ok(ReturnData::RequestCompositor),
            ExWlShellEvent::CompositorProvide(compositor, handle) => {
                self.compositor = Some(((*compositor).clone(), (*handle).clone()));
                // During the handshake exwlshellev accepts only initialization replies.
                return Ok(ReturnData::None);
            }
            ExWlShellEvent::UserEvent(()) => self.deadline = Instant::now(),
            ExWlShellEvent::RequestMessages(
                DispatchMessage::OutputAdded(_)
                | DispatchMessage::OutputUpdated(_)
                | DispatchMessage::OutputRemoved(_),
            ) => {
                self.deadline = Instant::now();
                state.request_refresh_all(RefreshRequest::NextFrame);
            }
            ExWlShellEvent::RequestMessages(DispatchMessage::Closed) => {
                if let Some(layer) = id.and_then(|id| self.windows.remove(&id)) {
                    self.scene.remove_output(layer.key);
                }
                self.deadline = Instant::now();
            }
            ExWlShellEvent::RequestMessages(message) => {
                if let Some(id) = id
                    && let Some(unit) = state.get_unit_with_id(id)
                {
                    if !self.windows.contains_key(&id) {
                        self.open_surface(state, id, unit)?;
                        self.deadline = Instant::now();
                    }
                    if let Some(layer) = self.windows.get(&id) {
                        self.route_input(
                            layer.key,
                            message,
                            state.get_pointers_iter().next().is_some(),
                        );
                    }
                }
            }
            ExWlShellEvent::NormalDispatch if state.get_pointers_iter().next().is_none() => {
                self.scene.cancel_pointer()
            }
            _ => {}
        }
        if Instant::now() >= self.deadline && !self.frame(state)? {
            return Ok(ReturnData::RequestExit);
        }
        state.request_refresh_all(RefreshRequest::At(self.deadline));
        Ok(ReturnData::None)
    }

    fn open_surface(
        &mut self,
        state: &WindowState<()>,
        id: Id,
        unit: &WindowStateUnit<()>,
    ) -> Result<()> {
        let (width, height) = unit.get_size();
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
            // The pod is a layer surface pinned bottom-right, as this overlay
            // needs the layer shell too, so the avatar starts centered here as
            // on every other platform.
            avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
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

    fn route_input(&mut self, window: u64, message: &DispatchMessage, available: bool) {
        if !available || matches!(message, DispatchMessage::Unfocus) {
            self.scene.cancel_pointer();
            return;
        }
        let action = match message {
            DispatchMessage::MouseEnter {
                surface_x,
                surface_y,
                ..
            }
            | DispatchMessage::MouseMotion {
                surface_x,
                surface_y,
                ..
            } => {
                self.cursor = Vec2::new(*surface_x as f32, *surface_y as f32);
                Action::Move
            }
            DispatchMessage::MouseButton { button, state, .. } => {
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

    fn frame(&mut self, state: &WindowState<()>) -> Result<bool> {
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

    fn sync_outputs(&mut self, state: &WindowState<()>) {
        self.windows.retain(|id, layer| {
            let Some(unit) = state.get_unit_with_id(*id) else {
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
            let (width, height) = unit.get_size();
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

    fn poll_events(&mut self, state: &WindowState<()>) {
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
            let unit = state.get_unit_with_id(id)?;
            (unit.get_wlsurface() == &drop.surface).then_some(layer.key)
        }) {
            self.scene.input(Input {
                window,
                local: Vec2::from_array(drop.position.map(|coordinate| coordinate as f32)),
                action: Action::Files(drop.paths),
            });
        }
    }

    fn commit_regions(&mut self, state: &WindowState<()>) {
        let Some((compositor, queue)) = &self.compositor else {
            return;
        };
        for (&id, layer) in &mut self.windows {
            let Some(unit) = state.get_unit_with_id(id) else {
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

fn surface_scale(unit: &WindowStateUnit<()>, width: u32, height: u32) -> f32 {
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
