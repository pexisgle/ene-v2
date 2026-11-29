//! A compositor-managed avatar window for Wayland without layer-shell.

use crate::control::Control;
use crate::desktop::{self, Output};
use bevy::{
    app::AppExit,
    prelude::*,
    window::{WindowClosed, WindowResolution},
};
use bevy_winit::{UpdateMode, WinitSettings};

pub(crate) fn setup(app: &mut App) {
    let output = Output {
        name: "Wayland".into(),
        origin: Vec2::ZERO,
        size: Vec2::new(480., 640.),
        units_per_logical_pixel: 1.,
    };
    let mut window = desktop::window(&output);
    window.resolution = WindowResolution::new(480, 640);
    window.decorations = false;
    app.world_mut().spawn((window, output));
    app.insert_resource(WinitSettings::desktop_app())
        .add_systems(
            PreUpdate,
            (|| None)
                .pipe(super::window_input::input)
                .before(desktop::pointer),
        )
        .add_systems(
            Update,
            (geometry, close, pace.run_if(resource_changed::<Control>)),
        );
}

fn pace(control: Res<Control>, mut settings: ResMut<WinitSettings>) {
    let mode = UpdateMode::reactive_low_power(control.into_inner().rate.interval());
    settings.focused_mode = mode;
    settings.unfocused_mode = mode;
}

fn geometry(mut windows: Query<(&Window, &mut Output), Changed<Window>>) {
    for (window, mut output) in &mut windows {
        let mut next = output.clone();
        next.size = Vec2::new(
            window.physical_width() as f32,
            window.physical_height() as f32,
        );
        next.units_per_logical_pixel = window.scale_factor();
        output.set_if_neq(next);
    }
}

fn close(mut closed: MessageReader<WindowClosed>, mut exit: MessageWriter<AppExit>) {
    if closed.read().next().is_some() {
        exit.write(AppExit::Success);
    }
}
