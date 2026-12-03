use super::{Native, Run};
use crate::overlay::{control::Control, desktop::Output};
use anyhow::Result;
use glam::Vec2;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    num::NonZeroIsize,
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

impl Run {
    pub(super) fn sync_monitors(
        &mut self,
        event_loop: &ActiveEventLoop,
        now: Instant,
    ) -> Result<()> {
        // Enumerating monitors and probing the foreground window both cross into
        // the compositor, so one poll serves every frame inside the interval.
        if self
            .last_sync
            .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(250))
        {
            self.last_sync = Some(now);
            self.scene.obscured = ene_platform_os::windows::avatar_obscured();
            self.monitors = event_loop.available_monitors().collect();
        }
        self.windows.retain(|_, window| {
            let exists = self.monitors.contains(&window.monitor);
            if !exists {
                self.scene.remove_output(window.output.key);
            }
            exists
        });
        for index in 0..self.monitors.len() {
            let monitor = self.monitors[index].clone();
            if let Some(window) = self
                .windows
                .values_mut()
                .find(|window| window.monitor == monitor)
            {
                let next = monitor_output(&monitor, window.output.key);
                if next != window.output {
                    window.window.set_outer_position(physical_position(&next));
                    let _immediate = window.window.request_inner_size(physical_size(&next));
                    window.output = next.clone();
                    self.scene.set_output(next);
                }
            } else {
                self.open_monitor(event_loop, monitor)?;
            }
        }
        Ok(())
    }

    fn open_monitor(&mut self, event_loop: &ActiveEventLoop, monitor: MonitorHandle) -> Result<()> {
        let output = monitor_output(&monitor, self.next_key);
        self.next_key += 1;
        let direct_composition = wgpu::Dx12SwapchainKind::DxgiFromVisual.with_env()
            == wgpu::Dx12SwapchainKind::DxgiFromVisual;
        let window = Arc::new(
            event_loop.create_window(
                Window::default_attributes()
                    .with_title("ene-client-avatar")
                    .with_inner_size(physical_size(&output))
                    .with_position(physical_position(&output))
                    .with_active(false)
                    .with_transparent(true)
                    // The composition visual supplies the pixels for this window.
                    .with_no_redirection_bitmap(direct_composition)
                    .with_window_level(WindowLevel::AlwaysOnTop)
                    .with_decorations(false)
                    .with_skip_taskbar(true)
                    .with_resizable(false),
            )?,
        );
        let hit_test = window.set_cursor_hittest(false).is_ok().then_some(false);
        if let Some(handle) = hwnd(&window) {
            ene_platform_os::windows::set_non_activating(handle);
        }
        let target = self.target(&window)?;
        self.scene.set_output(output.clone());
        self.windows.insert(
            window.id(),
            Native {
                target,
                window,
                output,
                cursor: None,
                hit_test,
                monitor,
            },
        );
        Ok(())
    }

    pub(super) fn sync_capture(&mut self) {
        if self.scene.pointer.captured()
            && !self.windows.values().any(|window| {
                hwnd(&window.window).is_some_and(ene_platform_os::windows::has_pointer_capture)
            })
        {
            self.scene.cancel_pointer();
        }
    }
}

impl Native {
    pub(super) fn sync_input(&mut self, scene: &Control) {
        let Some(point) = cursor_position() else {
            return;
        };
        let output = &self.output;
        let local = output.logical_position(point);
        let hit = scene.pointer.captured()
            || scene
                .regions
                .get(&output.key)
                .is_some_and(|regions| regions.contains(local));
        if self.hit_test != Some(hit) && self.window.set_cursor_hittest(hit).is_ok() {
            self.hit_test = Some(hit);
            if let Some(handle) = hwnd(&self.window) {
                ene_platform_os::windows::set_non_activating(handle);
            }
        }
    }
}

fn monitor_output(monitor: &MonitorHandle, key: u64) -> Output {
    let position = monitor.position();
    let size = monitor.size();
    Output {
        key,
        name: monitor.name().unwrap_or_else(|| format!("monitor-{key}")),
        origin: Vec2::new(position.x as f32, position.y as f32),
        size: Vec2::new(size.width as f32, size.height as f32),
        avatar_anchor: Output::CENTERED_AVATAR_ANCHOR,
        units_per_logical_pixel: monitor.scale_factor() as f32,
        buffer_scale: 1.,
    }
}

fn physical_size(output: &Output) -> PhysicalSize<u32> {
    PhysicalSize::new(output.size.x as u32, output.size.y as u32)
}

fn physical_position(output: &Output) -> PhysicalPosition<i32> {
    PhysicalPosition::new(output.origin.x as i32, output.origin.y as i32)
}

pub(super) fn cursor_position() -> Option<Vec2> {
    let (x, y) = ene_platform_os::windows::cursor_position()?;
    Some(Vec2::new(x as f32, y as f32))
}

fn hwnd(window: &Window) -> Option<NonZeroIsize> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd),
        _ => None,
    }
}
