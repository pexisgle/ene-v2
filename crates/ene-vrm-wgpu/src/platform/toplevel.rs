//! A compositor-managed avatar window for Wayland without layer-shell.

use crate::desktop::{self, Output};
use bevy::{prelude::*, window::WindowResolution};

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
    app.add_systems(
        PreUpdate,
        (|| None)
            .pipe(super::window_input::input)
            .before(desktop::pointer),
    )
    .add_systems(Update, geometry);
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
