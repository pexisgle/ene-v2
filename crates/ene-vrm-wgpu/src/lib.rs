//! In-process VRM overlay driven by Bevy and its wgpu render backend.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![forbid(unsafe_code)]

use bevy::app::{TaskPoolOptions, TaskPoolPlugin};
use bevy::prelude::*;
use bevy::render::settings::{MemoryHints, WgpuSettings};
use bevy::render::{Render, RenderApp, RenderPlugin, settings::RenderCreation};
use ene_client_core::{
    avatar::{FrameOutput, Request},
    frame::AvatarFrameState,
    pacing::FrameRate,
};
use ene_vrm::VrmPlugin;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

pub struct Overlay {
    pub commands: CommandSender,
    pub events: flume::Receiver<FrameOutput>,
}

#[derive(Debug)]
pub struct Worker {
    thread: thread::JoinHandle<bevy::app::AppExit>,
    restartable: Arc<AtomicBool>,
}

impl Worker {
    /// Joins the worker and reports whether its platform event loop can be recreated.
    pub fn join(self) -> bool {
        match self.thread.join() {
            Ok(exit) if exit.is_success() => {}
            Ok(exit) => tracing::debug!(?exit, "avatar overlay stopped"),
            Err(_) => tracing::warn!("avatar overlay thread panicked"),
        }
        self.restartable.load(Ordering::Relaxed)
    }
}

pub struct CommandSender {
    input: Option<flume::Sender<Request>>,
    #[cfg(target_os = "linux")]
    wake: exwlshellev::calloop::channel::Sender<()>,
}

impl CommandSender {
    pub async fn send(&self, request: Request) -> std::io::Result<()> {
        // `input` can only be taken by Drop, which requires exclusive access.
        let Some(input) = self.input.as_ref() else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        input
            .send_async(request)
            .await
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        #[cfg(target_os = "linux")]
        let _disconnected = self.wake.send(());
    }
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        drop(self.input.take());
        self.wake();
    }
}

impl Overlay {
    pub fn start(
        layout_path: PathBuf,
        frame: Arc<AvatarFrameState>,
    ) -> std::io::Result<(Self, Worker)> {
        let (input, requests) = flume::bounded(64);
        let (output, events) = flume::bounded(128);
        #[cfg(target_os = "linux")]
        let (wake, wake_rx) = exwlshellev::calloop::channel::channel();
        let control = control::Control {
            output,
            rate: FrameRate::Paused,
            obscured: false,
        };
        // Winit permits only one event loop in the lifetime of a process.
        let restartable = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let layer_restartable = restartable.clone();
        let thread = thread::Builder::new()
            .name("ene-overlay".into())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                let layer = match ene_overlay_shell::wayland::open() {
                    Ok(layer) => layer,
                    Err(error) => {
                        tracing::warn!(%error, "Wayland overlay unavailable");
                        return bevy::app::AppExit::error();
                    }
                };
                #[cfg(target_os = "linux")]
                let use_winit = layer.is_none();
                #[cfg(not(target_os = "linux"))]
                let use_winit = true;
                #[cfg(target_os = "linux")]
                layer_restartable.store(!use_winit, Ordering::Relaxed);
                let mut app = build(use_winit);
                #[cfg(target_os = "linux")]
                if let Some(state) = layer {
                    app.insert_non_send(wake_rx);
                    platform::wayland::setup(&mut app, state);
                } else {
                    app.add_plugins(platform::toplevel::setup);
                }
                if let Some(layout) = desktop::Layout::open(layout_path) {
                    app.insert_resource(layout);
                }
                control::setup(&mut app, requests, control, frame);
                app.run()
            })?;
        Ok((
            Self {
                commands: CommandSender {
                    input: Some(input),
                    #[cfg(target_os = "linux")]
                    wake,
                },
                events,
            },
            Worker {
                thread,
                restartable,
            },
        ))
    }
}

impl std::fmt::Debug for CommandSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandSender").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Overlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overlay").finish_non_exhaustive()
    }
}

mod character;
mod control;
mod desktop;
mod platform;
mod rendering;

fn build(_use_winit: bool) -> App {
    #[cfg(windows)]
    ene_platform_os::windows::configure_avatar_swapchain();

    let mut app = App::new();
    app.insert_resource(ClearColor(Color::NONE));
    // Avoid spreading tiny per-frame jobs across compute workers.
    let mut task_pool_options = TaskPoolOptions::default();
    task_pool_options.compute.max_threads = 1;
    let plugins = DefaultPlugins
        .build()
        .disable::<bevy::log::LogPlugin>()
        .disable::<bevy::app::TerminalCtrlCHandlerPlugin>();
    #[cfg(windows)]
    let plugins = plugins.set(bevy::winit::WinitPlugin {
        run_on_any_thread: true,
    });
    app.add_plugins(
        plugins
            .set(TaskPoolPlugin { task_pool_options })
            .disable::<bevy::picking::input::PointerInputPlugin>()
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: bevy::window::ExitCondition::DontExit,
                ..default()
            })
            .set(AssetPlugin {
                file_path: ".".into(),
                // The client explicitly selects the avatar files; only those
                // loads are approved, in `character::reload`.
                unapproved_path_mode: bevy::asset::UnapprovedPathMode::Deny,
                ..default()
            })
            .set(RenderPlugin {
                render_creation: RenderCreation::Automatic(Box::new(WgpuSettings {
                    memory_hints: MemoryHints::MemoryUsage,
                    #[cfg(windows)]
                    backends: Some(bevy::render::settings::Backends::DX12),
                    ..default()
                })),
                ..default()
            }),
    );
    #[cfg(target_os = "linux")]
    if _use_winit {
        app.add_plugins(bevy_winit::WinitPlugin {
            run_on_any_thread: true,
        });
    }
    app.add_plugins((
        VrmPlugin,
        character::setup,
        desktop::setup,
        rendering::setup,
    ));
    #[cfg(windows)]
    app.add_plugins(platform::windows::setup);
    // Avoid dispatch overhead between the dependency-ordered VRM systems.
    app.edit_schedule(PostUpdate, |schedule| {
        schedule.set_executor(bevy::ecs::schedule::SingleThreadedExecutor::new());
    });
    // Small avatar scenes spend more CPU dispatching render systems than they
    // save by running them concurrently. Pipelined rendering stays enabled.
    app.sub_app_mut(RenderApp)
        .edit_schedule(Render, |schedule| {
            schedule.set_executor(bevy::ecs::schedule::SingleThreadedExecutor::new());
        });
    app
}
