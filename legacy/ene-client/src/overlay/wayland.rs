//! One transparent layer-shell surface per Wayland output.

mod drops;

use super::stage::{Input, Stage};
use anyhow::{Result, anyhow};
use drops::Drops;
use ene_vrm_wgpu::{
    Output,
    gpu::{self, Graphics, Target},
};
use exwlshellev::{
    ExWlEventLoopBuilder, ExWlEventLoopPreBuilder, ExWlGlobalShellState, ExWlShellBroadcast,
    ExWlShellEvent, ExWlShellHandler, ExWlShellState, HaveIdEventContext, NoIdEventContext,
    RefreshEventContext, WithConnection,
    calloop::timer::{TimeoutAction, Timer},
    id::Id,
    reexport::{
        Anchor, KeyboardInteractivity, Layer,
        wayland_client::{ButtonState, WEnum},
    },
};
use glam::{IVec2, Vec2};
use std::{collections::HashMap, sync::mpsc::SyncSender, time::Instant};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};

type State = ExWlGlobalShellState<()>;

/// The left and the right button, as Linux numbers them.
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

pub(super) struct Shell {
    state: ExWlEventLoopPreBuilder<()>,
    drops: Drops,
}

struct Registry;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The layer shell, where the compositor has one.
pub(super) fn open() -> Result<Option<Shell>> {
    let connection = Connection::connect_to_env()?;
    // File drops read the same registry, so one round trip covers both.
    let (globals, _) = registry_queue_init::<Registry>(&connection)?;
    let layers = globals.contents().with_list(|items| {
        items
            .iter()
            .any(|global| global.interface == "zwlr_layer_shell_v1" && global.version >= 3)
    });
    if !layers {
        return Ok(None);
    }
    let drops = Drops::open(&connection, &globals);
    // exwlshellev attaches no buffer of its own, so wgpu owns every surface.
    let state = ExWlEventLoopBuilder::new("ene-client-avatar")
        .with_connection(WithConnection::from(connection))
        .with_allscreens()
        .with_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right)
        .with_layer(Layer::Top)
        .with_exclusive_zone(-1)
        .with_keyboard_interacivity(KeyboardInteractivity::None)
        .with_events_transparent(true)
        .prebuild()?;
    Ok(Some(Shell { state, drops }))
}

/// Draws `stage` until it stops.
pub(super) fn run(stage: Stage, shell: Shell) -> Result<()> {
    let (failure, failed) = std::sync::mpsc::sync_channel(1);
    let run = Run {
        stage,
        instance: gpu::instance(),
        gpu: None,
        surfaces: HashMap::new(),
        cursor: Vec2::ZERO,
        drops: Some(shell.drops),
        ticking: false,
        due: false,
        failure,
    };
    shell
        .state
        .attach(run)
        .and_then(exwlshellev::ExWlEventLoop::run)
        .map_err(|error| anyhow!("{error}"))?;
    failed.try_recv().map_or(Ok(()), Err)
}

struct Run {
    stage: Stage,
    surfaces: HashMap<Id, Surface>,
    gpu: Option<Graphics>,
    instance: wgpu::Instance,
    /// Where the pointer was last, in logical pixels.
    cursor: Vec2,
    /// Tells of dropped files, for as long as it can be read.
    drops: Option<Drops>,
    /// Whether the clock runs that makes frames due.
    ticking: bool,
    /// Whether a frame is due.
    due: bool,
    failure: SyncSender<anyhow::Error>,
}

struct Surface {
    /// The name of the output it covers.
    output: String,
    target: Target,
    geometry: Geometry,
    /// Where it takes the pointer, once the compositor was told.
    region: Option<Vec<(IVec2, IVec2)>>,
}

/// Where a surface is and how large it is drawn.
#[derive(Clone, Copy, PartialEq)]
struct Geometry {
    position: (i32, i32),
    size: (u32, u32),
    scale: f64,
}

impl ExWlShellHandler for Run {
    type Ret = ();

    fn on_window_event(&mut self, mut context: HaveIdEventContext<Self>, event: ExWlShellEvent) {
        let id = context.id();
        if matches!(event, ExWlShellEvent::Closed) {
            if let Some(surface) = self.surfaces.remove(&id) {
                self.stage.remove_output(&surface.output);
            }
            return;
        }
        let mut pointers = context.global_state_mut().get_pointers_iter();
        if pointers.next().is_none() || matches!(event, ExWlShellEvent::Unfocus) {
            self.stage.let_go();
        } else if let Some(surface) = self.surfaces.get(&id)
            && let Some(input) = input(&event, &mut self.cursor)
        {
            self.stage.input(&surface.output, self.cursor, input);
        }
    }

    fn on_broadcast(&mut self, _: NoIdEventContext<Self>, _: ExWlShellBroadcast) {}

    fn on_refresh(&mut self, _: RefreshEventContext<Self>) {}

    fn on_normal_dispatch(&mut self, mut context: NoIdEventContext<Self>) {
        if !std::mem::replace(&mut self.ticking, true) {
            let ticking =
                context
                    .loop_handle()
                    .insert_source(Timer::immediate(), |_, (), event_loop| {
                        let run = event_loop.window_context();
                        run.due = true;
                        TimeoutAction::ToDuration(run.stage.interval())
                    });
            if let Err(error) = ticking {
                let error = anyhow!("the overlay has no clock: {error}");
                return self.fail(context.global_state_mut(), error);
            }
        }
        let state = context.global_state_mut();
        if self.stage.stopped() {
            state.exit();
        } else if std::mem::take(&mut self.due)
            && let Err(error) = self.frame(state)
        {
            self.fail(state, error);
        }
    }
}

/// What a pointer event does, keeping `cursor` where the pointer is.
fn input(event: &ExWlShellEvent, cursor: &mut Vec2) -> Option<Input> {
    match event {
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
            *cursor = Vec2::new(*surface_x as f32, *surface_y as f32);
            Some(Input::Move)
        }
        ExWlShellEvent::MouseButton { button, state, .. } => {
            let pressed = *state == WEnum::Value(ButtonState::Pressed);
            match (*button, pressed) {
                (LEFT, true) => Some(Input::Press),
                (LEFT, false) => Some(Input::Release),
                (RIGHT, true) => Some(Input::MenuPress),
                (RIGHT, false) => Some(Input::MenuRelease),
                _ => None,
            }
        }
        _ => None,
    }
}

impl Run {
    fn fail(&self, state: &mut State, error: anyhow::Error) {
        let _closed = self.failure.try_send(error);
        state.exit();
    }

    fn frame(&mut self, state: &State) -> Result<()> {
        self.sync(state)?;
        self.take_drops(state);
        if let Some(gpu) = &self.gpu {
            gpu.available()?;
        }
        self.stage.tick(Instant::now(), self.gpu.as_ref());
        self.take_pointer(state);
        let Some(gpu) = &self.gpu else { return Ok(()) };
        for surface in self.surfaces.values_mut() {
            if let Some(output) = self.stage.output(&surface.output) {
                let characters = self.stage.characters();
                surface
                    .target
                    .render(gpu, output, characters, self.stage.time)?;
            }
        }
        Ok(())
    }

    /// Follows the surfaces the compositor added, changed and took away.
    fn sync(&mut self, state: &State) -> Result<()> {
        let stage = &mut self.stage;
        self.surfaces.retain(|id, surface| {
            let there = state.shell_state(*id).is_some();
            if !there {
                stage.remove_output(&surface.output);
            }
            there
        });
        for unit in state.get_unit_iter() {
            let (id, size) = (unit.id(), unit.physical_size());
            let Some(info) = state.get_output_info(id) else {
                continue;
            };
            let (Some(position), Some(name)) = (info.logical_position, info.name) else {
                continue;
            };
            let geometry = Geometry {
                position,
                size: (size.width, size.height),
                scale: unit.scale_float(),
            };
            let known = self.surfaces.get(&id);
            if size.width == 0
                || size.height == 0
                || known.is_some_and(|known| known.geometry == geometry)
            {
                continue;
            }
            self.stage.set_output(Output {
                name: name.clone(),
                origin: Vec2::new(position.0 as f32, position.1 as f32),
                size: Vec2::new(size.width as f32, size.height as f32),
                // Unplaced xdg_toplevels can open at the center of this output.
                avatar_anchor: Vec2::new(0.83, 0.8),
                units_per_logical_pixel: 1.,
                buffer_scale: buffer_scale(unit, size.width, size.height),
            });
            let target = match self.surfaces.remove(&id) {
                Some(known) => known.target,
                None => self.target(unit)?,
            };
            let surface = Surface {
                output: name,
                target,
                geometry,
                region: None,
            };
            self.surfaces.insert(id, surface);
        }
        Ok(())
    }

    fn target(&mut self, unit: &ExWlShellState<()>) -> Result<Target> {
        let surface = self.instance.create_surface(unit.gen_wrapper())?;
        let gpu = match &mut self.gpu {
            Some(gpu) => gpu,
            slot => slot.insert(Graphics::open(&self.instance, Some(&surface))?),
        };
        Target::new(gpu, surface)
    }

    /// Takes in dropped files.
    fn take_drops(&mut self, state: &State) {
        let Some(drops) = self.drops.as_mut() else {
            return;
        };
        let dropped = match drops.poll() {
            Ok(dropped) => dropped,
            Err(error) => {
                tracing::warn!(%error, "file drops are no longer noticed");
                self.drops = None;
                return;
            }
        };
        let Some(dropped) = dropped else { return };
        let on = self.surfaces.iter().find(|(id, _)| {
            let unit = state.shell_state(**id);
            unit.is_some_and(|unit| unit.get_wlsurface() == &dropped.surface)
        });
        if let Some((_, surface)) = on {
            let at = Vec2::from_array(dropped.position.map(|coordinate| coordinate as f32));
            let files = Input::Files(dropped.paths);
            self.stage.input(&surface.output, at, files);
        }
    }

    /// Takes the pointer where a character is and lets it through elsewhere.
    fn take_pointer(&mut self, state: &State) {
        let (compositor, queue) = (state.wl_compositor(), state.qh());
        for (&id, surface) in &mut self.surfaces {
            let (Some(unit), Some(output)) =
                (state.shell_state(id), self.stage.output(&surface.output))
            else {
                continue;
            };
            let next: Vec<_> = self
                .stage
                .regions(output)
                .map(|(_, rect)| (rect.min.floor().as_ivec2(), rect.max.ceil().as_ivec2()))
                .collect();
            if surface.region.as_ref() != Some(&next) {
                let region = compositor.create_region(queue, ());
                for &(min, max) in &next {
                    region.add(min.x, min.y, max.x - min.x, max.y - min.y);
                }
                let wayland = unit.get_wlsurface();
                wayland.set_input_region(Some(&region));
                region.destroy();
                wayland.commit();
                surface.region = Some(next);
            }
        }
    }
}

/// Has the compositor show the surface at its logical size, and returns how many
/// pixels that takes for each logical one.
fn buffer_scale(unit: &ExWlShellState<()>, width: u32, height: u32) -> f32 {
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
