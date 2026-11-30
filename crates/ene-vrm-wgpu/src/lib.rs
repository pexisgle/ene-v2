//! In-process VRM overlay driven by Bevy and its wgpu render backend.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
#![forbid(unsafe_code)]

use bevy::app::{PluginsState, TaskPoolOptions, TaskPoolPlugin};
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
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
};

pub struct Overlay {
    pub commands: CommandSender,
    pub events: flume::Receiver<FrameOutput>,
}

/// A new scene can use the same native event loop after the previous scene exits.
#[derive(Debug)]
pub struct OverlayThread(mpsc::Sender<Scene>);

#[derive(Debug)]
pub struct Worker(flume::Receiver<()>);

impl Worker {
    pub async fn finished(self) -> bool {
        self.0.recv_async().await.is_ok()
    }
}

struct Scene {
    requests: flume::Receiver<Request>,
    control: control::Control,
    #[cfg(target_os = "linux")]
    wake: exwlshellev::calloop::channel::Channel<()>,
    finished: flume::Sender<()>,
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

impl OverlayThread {
    pub fn new(layout: PathBuf, frame: Arc<AvatarFrameState>) -> io::Result<Self> {
        let (sender, scenes) = mpsc::channel::<Scene>();
        thread::Builder::new()
            .name("ene-overlay".into())
            .spawn(move || {
                #[cfg(any(windows, target_os = "linux"))]
                let mut native_loop = None;
                for scene in scenes {
                    let finished = scene.finished.clone();
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        #[cfg(any(windows, target_os = "linux"))]
                        let exit = scene.run(layout.clone(), frame.clone(), &mut native_loop);
                        #[cfg(not(any(windows, target_os = "linux")))]
                        let exit = scene.run(layout.clone(), frame.clone());
                        exit
                    }));
                    report_exit(result);
                    let _closed = finished.send(());
                }
            })?;
        Ok(Self(sender))
    }

    pub fn start(&self) -> io::Result<(Overlay, Worker)> {
        let (input, requests) = flume::bounded(64);
        let (output, events) = flume::bounded(128);
        let (finished, stopped) = flume::bounded(1);
        #[cfg(target_os = "linux")]
        let (wake, wake_rx) = exwlshellev::calloop::channel::channel();
        self.0
            .send(Scene {
                requests,
                control: control::Control {
                    output,
                    rate: FrameRate::Paused,
                    obscured: false,
                },
                #[cfg(target_os = "linux")]
                wake: wake_rx,
                finished,
            })
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok((
            Overlay {
                commands: CommandSender {
                    input: Some(input),
                    #[cfg(target_os = "linux")]
                    wake,
                },
                events,
            },
            Worker(stopped),
        ))
    }
}

fn report_exit(result: std::thread::Result<anyhow::Result<AppExit>>) {
    let reason = match result {
        Ok(Ok(exit)) if exit.is_success() => return,
        Ok(Ok(exit)) => format!("avatar overlay stopped ({exit:?})"),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "avatar overlay scene panicked".into(),
    };
    tracing::warn!(%reason, "avatar overlay unavailable");
}

impl Scene {
    fn run(
        self,
        layout: PathBuf,
        frame: Arc<AvatarFrameState>,
        #[cfg(any(windows, target_os = "linux"))] native_loop: &mut Option<
            winit::event_loop::EventLoop<()>,
        >,
    ) -> anyhow::Result<AppExit> {
        #[cfg(target_os = "linux")]
        let layer = ene_overlay_shell::wayland::open()?;
        let mut app = build();
        if let Some(layout) = desktop::Layout::open(layout) {
            app.insert_resource(layout);
        }
        control::setup(&mut app, self.requests, self.control, frame);
        #[cfg(target_os = "linux")]
        if let Some(state) = layer {
            app.insert_non_send(self.wake);
            platform::wayland::setup(&mut app, state);
            return Ok(app.run());
        }
        #[cfg(target_os = "linux")]
        app.add_plugins(platform::toplevel::setup);
        #[cfg(any(windows, target_os = "linux"))]
        return platform::native::run(app, native_loop);
        #[cfg(not(any(windows, target_os = "linux")))]
        Ok(app.run())
    }
}

pub(crate) fn finish_plugins(app: &mut App) {
    while app.plugins_state() != PluginsState::Ready {
        bevy::tasks::tick_global_task_pools_on_main_thread();
    }
    app.finish();
    app.cleanup();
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

fn build() -> App {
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
