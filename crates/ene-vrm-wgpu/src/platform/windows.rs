use super::{window_input::input, windows_outputs::outputs};
use crate::desktop::{self, HitRegions, Output};
use bevy::{
    camera::visibility::VisibilitySystems,
    picking::{hover::PointerCaptureMap, pointer::PointerId},
    prelude::*,
    window::{CursorOptions, Monitor, RawHandleWrapper},
};
use bevy_winit::WinitMonitors;

pub fn setup(app: &mut App) {
    app.init_resource::<WinitMonitors>()
        .add_systems(
            PreUpdate,
            (read_monitors.pipe(outputs), cursor_position.pipe(input))
                .chain()
                .before(desktop::pointer),
        )
        .add_systems(PreUpdate, cancel_lost_capture.after(desktop::pointer))
        .add_systems(
            PostUpdate,
            hit_test.after(VisibilitySystems::CheckVisibility),
        );
}

fn read_monitors(
    native: Res<WinitMonitors>,
    monitors: Query<Entity, With<Monitor>>,
) -> Vec<(Entity, Output)> {
    let native = native.into_inner();
    monitors
        .iter()
        .filter_map(|entity| {
            // Bevy's Monitor component is a creation-time snapshot.
            let monitor = native.find_entity(entity)?;
            let position = monitor.position();
            let size = monitor.size();
            Some((
                entity,
                Output {
                    name: monitor
                        .name()
                        .unwrap_or_else(|| format!("monitor-{}", entity.to_bits())),
                    origin: Vec2::new(position.x as f32, position.y as f32),
                    size: Vec2::new(size.width as f32, size.height as f32),
                    units_per_logical_pixel: monitor.scale_factor() as f32,
                },
            ))
        })
        .collect()
}

fn hit_test(
    capture: Res<PointerCaptureMap>,
    mut windows: Query<(&Output, &HitRegions, &mut CursorOptions)>,
) {
    let Some(point) = cursor_position() else {
        return;
    };
    let captured = capture.into_inner().is_captured(&PointerId::Mouse);
    for (output, regions, mut cursor) in &mut windows {
        let local = (point - output.origin) / output.units_per_logical_pixel;
        // shortcut: input switching follows rendering FPS; keep it here unless measured lag is unacceptable.
        let hit =
            captured || regions.contains_cell(output.size / output.units_per_logical_pixel, local);
        if cursor.hit_test != hit {
            cursor.hit_test = hit;
        }
    }
}

fn cursor_position() -> Option<Vec2> {
    let (x, y) = ene_platform_os::windows::cursor_position()?;
    Some(Vec2::new(x as f32, y as f32))
}

pub(super) fn non_activating(handle: &RawHandleWrapper) {
    if let raw_window_handle::RawWindowHandle::Win32(handle) = handle.get_window_handle() {
        ene_platform_os::windows::set_non_activating(handle.hwnd);
    }
}

fn cancel_lost_capture(
    handles: Query<&RawHandleWrapper, With<Output>>,
    capture: Res<PointerCaptureMap>,
    mut commands: Commands,
) {
    if !capture.into_inner().is_captured(&PointerId::Mouse) {
        return;
    }
    let captured = handles.iter().any(|handle| {
        let raw_window_handle::RawWindowHandle::Win32(handle) = handle.get_window_handle() else {
            return false;
        };
        ene_platform_os::windows::has_pointer_capture(handle.hwnd)
    });
    if !captured {
        commands.queue(|world: &mut World| {
            desktop::cancel_pointer(world);
            desktop::pointer(world);
        });
    }
}
