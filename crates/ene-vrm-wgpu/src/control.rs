mod actor;
#[cfg(windows)]
pub(crate) mod perch;
mod snapshot;

use crate::character::{Character, MotionOutcome, Notification, cancel_motion, cancel_motions};
use actor::{
    apply_add_or_set, apply_expression, apply_look_at, apply_motion, apply_place, apply_position,
    apply_update,
};
use anyhow::Result;
use bevy::{
    app::{AppExit, MainScheduleOrder},
    ecs::schedule::ScheduleLabel,
    prelude::*,
};
use ene_client_core::{
    avatar::{
        AvatarEvent, AvatarStatus, Command, FrameOutput, Rejected, RendererSnapshot, Request,
    },
    frame::AvatarFrameState,
    pacing::FrameRate,
};
use snapshot::snapshot;
use std::sync::Arc;

#[derive(Resource)]
pub struct Control {
    pub output: flume::Sender<FrameOutput>,
    pub rate: FrameRate,
    pub obscured: bool,
}

#[derive(Resource)]
struct Frame(Arc<AvatarFrameState>);

#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FrameEnd;

enum Disposition {
    Reply(Option<RendererSnapshot>),
    Deferred,
}

pub fn setup(
    app: &mut App,
    input: flume::Receiver<Request>,
    control: Control,
    frame: Arc<AvatarFrameState>,
) {
    app.add_systems(Startup, ready)
        .add_systems(PreUpdate, pace.after(sample_audio))
        .insert_resource(control)
        .insert_resource(Frame(frame))
        .insert_resource(Inbox(input))
        .add_systems(PreUpdate, (requests, sample_audio).chain())
        .add_systems(PostUpdate, publish.after(crate::character::notify_finished));
    #[cfg(windows)]
    app.add_systems(PreUpdate, poll_visibility.before(pace));
    app.world_mut()
        .resource_mut::<MainScheduleOrder>()
        .insert_after(Last, FrameEnd);
}

fn pace(
    frame: Res<Frame>,
    characters: Query<&Character>,
    outputs: Query<&crate::desktop::Output>,
    capture: Res<bevy::picking::hover::PointerCaptureMap>,
    mut control: ResMut<Control>,
) {
    let mut has_work = false;
    let frame = &frame.into_inner().0;
    let mut active = frame.playing()
        || capture
            .into_inner()
            .is_captured(&bevy::picking::pointer::PointerId::Mouse);
    for character in &characters {
        has_work |= character.needs_frame(!outputs.is_empty());
        active |= character.gesturing();
    }
    let rate = FrameRate::select(has_work, active, control.obscured || frame.locked());
    if control.rate != rate {
        tracing::debug!(
            fps = rate.fps(),
            obscured = control.obscured,
            "overlay cadence changed"
        );
        control.rate = rate;
    }
}

#[cfg(windows)]
fn poll_visibility(mut last: Local<Option<std::time::Instant>>, mut control: ResMut<Control>) {
    let now = std::time::Instant::now();
    if last.is_some_and(|stamp| now.duration_since(stamp) < std::time::Duration::from_millis(250)) {
        return;
    }
    *last = Some(now);
    let obscured = ene_platform_os::windows::avatar_obscured();
    if control.obscured != obscured {
        control.obscured = obscured;
    }
}

fn ready(control: Res<Control>) {
    let _disconnected = control.into_inner().output.try_send(FrameOutput::Ready);
}

#[derive(Resource)]
struct Inbox(flume::Receiver<Request>);

fn sample_audio(frame: Res<Frame>, mut characters: Query<&mut Character>) {
    frame.into_inner().0.speaking(|speaker, rms| {
        for mut character in &mut characters {
            character.lip = if character.id == speaker { rms } else { 0. };
        }
    });
}

/// Exclusive on purpose: a batch that arrives in one frame is applied to the
/// World immediately, so `add` followed by `get` in the same batch is coherent
/// and no artificial one-request-per-frame throttle is needed.
fn requests(world: &mut World, avatars: &mut QueryState<(Entity, &mut Character)>) {
    for _ in 0..64 {
        let request = match world.resource::<Inbox>().0.try_recv() {
            Ok(request) => request,
            Err(flume::TryRecvError::Empty) => break,
            Err(flume::TryRecvError::Disconnected) => {
                cancel_motions(world);
                world.write_message(AppExit::Success);
                break;
            }
        };
        let id = request.id;
        let quitting = matches!(request.command, Command::Quit {});
        let result = match apply_command(world, avatars, request) {
            Ok(Disposition::Deferred) => continue,
            Ok(Disposition::Reply(value)) => Ok(value),
            Err(error) => Err(error),
        };
        // A one-way notification has no id and must not answer, or the client
        // would have to drain replies it never asked for.
        if !send_command_reply(world, id, result) || quitting {
            return;
        }
    }
}

fn find_target_entity(
    world: &mut World,
    avatars: &mut QueryState<(Entity, &mut Character)>,
    command: &Command,
) -> Option<Entity> {
    let target_name = match command {
        Command::Add { character, .. }
        | Command::Set { character, .. }
        | Command::Update { character, .. }
        | Command::Motion { character, .. }
        | Command::Remove { character }
        | Command::Center { character, .. }
        | Command::Expression { character, .. }
        | Command::LookAt { character, .. }
        | Command::Resize { character, .. }
        | Command::Place { character, .. } => character.as_str(),
        _ => return None,
    };
    avatars
        .iter(world)
        .find(|(_, c)| c.id == target_name)
        .map(|(entity, _)| entity)
}

fn apply_command(
    world: &mut World,
    avatars: &mut QueryState<(Entity, &mut Character)>,
    request: Request,
) -> Result<Disposition> {
    let Request { id, command } = request;
    let target = find_target_entity(world, avatars, &command);
    let applied = match command {
        Command::Add { character, config } => {
            apply_add_or_set(world, true, target, character, config)
        }
        Command::Set { character, config } => {
            apply_add_or_set(world, false, target, character, config)
        }
        Command::Update { character, config } => apply_update(world, target, character, config),
        Command::Motion {
            motion, looping, ..
        } => {
            apply_motion(world, target, motion, looping, id)?;
            return Ok(Disposition::Deferred);
        }
        Command::Get {} => {
            return world
                .run_system_cached(snapshot)
                .map(|value| Disposition::Reply(Some(value)))
                .map_err(|error| anyhow::anyhow!("{error}"));
        }
        Command::Remove { .. } => {
            let entity = target.ok_or(anyhow::anyhow!("unknown character"))?;
            cancel_motion(world, entity);
            world.despawn(entity);
            Ok(())
        }
        Command::Center { monitor, .. } => apply_position(world, target, monitor, None),
        Command::Resize { size_percent, .. } => {
            anyhow::ensure!(
                (50.0..=200.0).contains(&size_percent),
                "invalid avatar scale"
            );
            let mut character = world
                .get_mut::<Character>(target.ok_or_else(|| anyhow::anyhow!("unknown character"))?)
                .ok_or_else(|| anyhow::anyhow!("unknown character"))?;
            character.config.size_percent = size_percent;
            Ok(())
        }
        Command::Expression { name, .. } => apply_expression(world, target, name),
        Command::LookAt {
            yaw_deg, pitch_deg, ..
        } => apply_look_at(world, target, yaw_deg, pitch_deg),
        Command::Place {
            monitor,
            position,
            follow_foreground,
            ..
        } => apply_place(world, target, monitor, position, follow_foreground),
        Command::Quit {} => {
            cancel_motions(world);
            world.write_message(AppExit::Success);
            Ok(())
        }
    };
    applied.map(|()| Disposition::Reply(None))
}

fn send_command_reply(
    world: &mut World,
    id: Option<u64>,
    result: Result<Option<RendererSnapshot>>,
) -> bool {
    match id {
        Some(id) => {
            if let Err(error) = world
                .resource::<Control>()
                .output
                .try_send(reply(id, result))
            {
                error!("renderer output unavailable: {error}");
                world.write_message(AppExit::error());
                return false;
            }
        }
        None => {
            if let Err(error) = result {
                warn!("dropped a one-way command: {error}");
            }
        }
    }
    true
}

fn reply(id: u64, result: Result<Option<RendererSnapshot>>) -> FrameOutput {
    FrameOutput::Reply {
        id,
        result: result.map_err(|error| Rejected(error.to_string())),
    }
}

/// Flush model and interaction events after command replies.
fn publish(
    control: Res<Control>,
    mut events: ResMut<Messages<Notification>>,
    mut motions: ResMut<Messages<MotionOutcome>>,
    mut exit: MessageWriter<AppExit>,
    characters: Query<&Character>,
    expressions: ene_vrm::FacialExpressions,
) {
    let output = &control.into_inner().output;
    let expressions = expressions.into_reader();
    let replies = motions
        .drain()
        .map(|motion| reply(motion.request, motion.result.map(|()| None)));
    let events = events.drain().map(|Notification(mut event)| {
        if let AvatarEvent::State {
            character,
            status: AvatarStatus::Ready | AvatarStatus::Suspended,
            expressions: supported,
            ..
        } = &mut event
            && let Some(root) = characters
                .iter()
                .find(|actor| actor.id == *character)
                .and_then(|actor| actor.root)
        {
            supported.extend(expressions(root));
        }
        if let AvatarEvent::State { status, .. } = &event {
            tracing::debug!(?status, "avatar model state changed");
        }
        FrameOutput::Event(event)
    });
    for message in replies.chain(events) {
        if let Err(error) = output.try_send(message) {
            if matches!(
                &error,
                flume::TrySendError::Full(FrameOutput::Event(AvatarEvent::Head { .. }))
            ) {
                continue;
            }
            error!("renderer output unavailable: {error}");
            exit.write(AppExit::error());
            break;
        }
    }
}

#[cfg(test)]
mod tests;
