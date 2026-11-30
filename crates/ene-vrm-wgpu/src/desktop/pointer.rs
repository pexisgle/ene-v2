//! Ordered native input over the projected avatar geometry.

use super::{HitRegions, Output, Placement};
use crate::character::{AvatarState, Character};
use ene_client_core::avatar::{AvatarEvent, FrameOutput, TouchRegion};
use glam::Vec2;
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug)]
pub(crate) enum Action {
    Move,
    Press,
    Release,
    MenuPress,
    MenuRelease,
    Files(Vec<PathBuf>),
}

pub(crate) struct Input {
    pub window: u64,
    pub local: Vec2,
    pub action: Action,
}

#[derive(Default)]
pub(crate) struct Pointer {
    drag: Option<Drag>,
    menu: Option<u64>,
}

struct Drag {
    actor: u64,
    start: Vec2,
    offset: Vec2,
    dragging: bool,
}

impl Pointer {
    pub fn captured(&self) -> bool {
        self.drag.is_some()
    }

    pub fn cancel(&mut self, characters: &[Character], events: &mut Vec<FrameOutput>) {
        self.menu = None;
        if let Some(drag) = self.drag.take()
            && drag.dragging
            && let Some(actor) = characters.iter().find(|actor| actor.key == drag.actor)
        {
            emit(
                events,
                AvatarEvent::Drag {
                    character: actor.id.clone(),
                    active: false,
                },
            );
        }
    }

    pub fn target(&self) -> Option<u64> {
        self.drag.as_ref().map(|drag| drag.actor).or(self.menu)
    }

    pub fn input(
        &mut self,
        input: Input,
        outputs: &[Output],
        regions: &HashMap<u64, HitRegions>,
        characters: &mut [Character],
        events: &mut Vec<FrameOutput>,
    ) -> Option<u64> {
        let Some(screen) = outputs.iter().find(|screen| screen.key == input.window) else {
            self.cancel(characters, events);
            return None;
        };
        let point = screen.desktop_position(input.local);
        let target = regions
            .get(&screen.key)
            .and_then(|regions| regions.target(input.local, characters));
        match input.action {
            Action::Press => {
                if let Some(actor) = characters.iter().find(|actor| Some(actor.key) == target)
                    && let Some(placement) = actor.placement
                {
                    self.drag = Some(Drag {
                        actor: actor.key,
                        start: point,
                        dragging: false,
                        offset: (placement.origin - point) / screen.units_per_logical_pixel,
                    });
                }
            }
            Action::Move | Action::Release => {
                let destination = outputs
                    .iter()
                    .find(|output| output.bounds().contains(point))
                    .unwrap_or(screen);
                if let Some(drag) = self.drag.as_mut() {
                    let place = DragPosition {
                        point,
                        screen,
                        destination,
                    };
                    if let Some(actor) = characters
                        .iter_mut()
                        .find(|actor| actor.key == drag.actor && actor.state == AvatarState::Ready)
                    {
                        let moved = drag.advance(
                            actor,
                            &place,
                            matches!(input.action, Action::Release),
                            events,
                        );
                        if matches!(input.action, Action::Release) {
                            self.drag = None;
                            return moved;
                        }
                    } else {
                        self.cancel(characters, events);
                    }
                }
            }
            Action::MenuPress => self.menu = target,
            Action::MenuRelease => {
                if let Some(pressed) = self.menu.take()
                    && target == Some(pressed)
                    && let Some(actor) = characters.iter().find(|actor| actor.key == pressed)
                {
                    emit(
                        events,
                        AvatarEvent::Menu {
                            character: actor.id.clone(),
                            monitor: screen.name.clone(),
                            position: point.round().as_ivec2().to_array(),
                        },
                    );
                }
            }
            Action::Files(paths) => {
                if !paths.is_empty()
                    && let Some(actor) = characters.iter().find(|actor| Some(actor.key) == target)
                {
                    emit(
                        events,
                        AvatarEvent::Files {
                            character: actor.id.clone(),
                            paths,
                        },
                    );
                }
            }
        }
        None
    }
}

struct DragPosition<'a> {
    point: Vec2,
    screen: &'a Output,
    destination: &'a Output,
}

impl Drag {
    fn advance(
        &mut self,
        actor: &mut Character,
        place: &DragPosition<'_>,
        released: bool,
        events: &mut Vec<FrameOutput>,
    ) -> Option<u64> {
        if !self.dragging
            && place.point.distance(self.start) > 4. * place.screen.units_per_logical_pixel
        {
            self.dragging = true;
            emit(
                events,
                AvatarEvent::Drag {
                    character: actor.id.clone(),
                    active: true,
                },
            );
            #[cfg(windows)]
            if actor.perch.take().is_some() {
                emit(
                    events,
                    AvatarEvent::PerchLost {
                        character: actor.id.clone(),
                    },
                );
            }
        }
        if self.dragging {
            actor.config.position =
                Some((place.destination.logical_position(place.point) + self.offset).to_array());
            actor.config.monitor = Some(place.destination.name.clone());
            actor.placement = Placement::new(
                &actor.config,
                std::slice::from_ref(place.destination),
                actor.placement.map_or(0., |p| p.depth),
            );
            if released {
                emit(
                    events,
                    AvatarEvent::Drag {
                        character: actor.id.clone(),
                        active: false,
                    },
                );
                return Some(actor.key);
            }
        } else if released {
            let touch = actor.head().map(|head| {
                let radius =
                    0.35 * actor.config.size_percent * place.screen.units_per_logical_pixel;
                if place.point.distance_squared(head) <= radius * radius {
                    TouchRegion::Head
                } else {
                    TouchRegion::Body
                }
            });
            emit(
                events,
                AvatarEvent::Click {
                    character: actor.id.clone(),
                    touch,
                },
            );
        }
        None
    }
}

fn emit(events: &mut Vec<FrameOutput>, event: AvatarEvent) {
    events.push(FrameOutput::Event(event));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{character::Config, desktop::Rect};

    fn output(key: u64, x: f32, scale: f32) -> Output {
        Output {
            key,
            name: format!("output-{key}"),
            origin: Vec2::new(x, 0.),
            size: Vec2::splat(200.),
            units_per_logical_pixel: scale,
            buffer_scale: 1.,
        }
    }

    fn setup() -> (
        Pointer,
        [Output; 2],
        HashMap<u64, HitRegions>,
        Vec<Character>,
    ) {
        let outputs = [output(0, 0., 1.), output(1, 200., 2.)];
        let regions = HashMap::from([
            (
                0,
                HitRegions(vec![(
                    1,
                    Rect {
                        min: Vec2::ZERO,
                        max: Vec2::splat(100.),
                    },
                )]),
            ),
            (1, HitRegions::default()),
        ]);
        let mut actor = Character::new(
            1,
            "avatar".into(),
            Config {
                position: Some([50., 50.]),
                ..Config::default()
            },
        );
        actor.state = AvatarState::Ready;
        actor.placement = Placement::new(&actor.config, &outputs, 0.);
        (Pointer::default(), outputs, regions, vec![actor])
    }

    #[test]
    fn release_outside_a_region_clicks_until_the_drag_threshold() {
        let (mut pointer, outputs, regions, mut characters) = setup();
        let mut events = Vec::new();
        for (x, action) in [(99., Action::Press), (102., Action::Release)] {
            pointer.input(
                Input {
                    window: 0,
                    local: Vec2::new(x, 50.),
                    action,
                },
                &outputs,
                &regions,
                &mut characters,
                &mut events,
            );
        }
        assert!(
            matches!(&events[..], [FrameOutput::Event(AvatarEvent::Click { character, .. })] if character == "avatar")
        );
        assert!(!pointer.captured());
    }

    #[test]
    fn release_alone_can_drag_across_outputs_and_preserves_the_logical_offset() {
        let (mut pointer, outputs, regions, mut characters) = setup();
        let mut events = Vec::new();
        for (window, action) in [(0, Action::Press), (1, Action::Release)] {
            pointer.input(
                Input {
                    window,
                    local: Vec2::splat(20.),
                    action,
                },
                &outputs,
                &regions,
                &mut characters,
                &mut events,
            );
        }
        assert_eq!(characters[0].config.monitor.as_deref(), Some("output-1"));
        assert_eq!(characters[0].config.position, Some([50., 50.]));
        assert!(matches!(
            &events[..],
            [
                FrameOutput::Event(AvatarEvent::Drag { active: true, .. }),
                FrameOutput::Event(AvatarEvent::Drag { active: false, .. })
            ]
        ));
        assert!(!pointer.captured());
    }

    #[test]
    fn cancellation_discards_the_synthetic_release_and_file_drops_use_frontmost_actor() {
        let (mut pointer, outputs, mut regions, mut characters) = setup();
        let mut other = Character::new(2, "front".into(), Config::default());
        other.state = AvatarState::Ready;
        other.placement = characters[0].placement;
        characters.push(other);
        let rect = regions[&0].0[0].1;
        regions.get_mut(&0).unwrap().0.push((2, rect));
        let mut events = Vec::new();
        let input = |action| Input {
            window: 0,
            local: Vec2::splat(50.),
            action,
        };
        pointer.input(
            input(Action::Press),
            &outputs,
            &regions,
            &mut characters,
            &mut events,
        );
        assert!(pointer.captured());
        pointer.cancel(&characters, &mut events);
        for action in [Action::Release, Action::Files(vec!["a.txt".into()])] {
            pointer.input(
                input(action),
                &outputs,
                &regions,
                &mut characters,
                &mut events,
            );
        }
        assert!(
            matches!(&events[..], [FrameOutput::Event(AvatarEvent::Files { character, .. })] if character == "front")
        );
        assert!(!pointer.captured());
    }

    #[test]
    fn projected_mesh_regions_keep_windows_cell_edges_and_gaps() {
        let regions = HitRegions(vec![
            (
                1,
                Rect {
                    min: Vec2::new(21., 21.),
                    max: Vec2::new(59., 119.),
                },
            ),
            (
                2,
                Rect {
                    min: Vec2::new(200., 40.),
                    max: Vec2::new(260., 140.),
                },
            ),
        ]);
        let size = Vec2::new(400., 300.);
        for (point, expected) in [
            (Vec2::new(40., 60.), true),
            (Vec2::new(220., 80.), true),
            (Vec2::new(20., 20.), true),
            (Vec2::new(59.9, 119.9), true),
            (Vec2::new(60., 120.), false),
            (Vec2::new(120., 70.), false),
            (Vec2::new(f32::NAN, 80.), false),
        ] {
            assert_eq!(regions.contains_cell(size, point), expected);
        }
    }
}
