//! "Be quiet for a while": how long a companion keeps its proactive side to
//! itself.
//!
//! The head reads the deadline from the person's own words and hands it to the
//! kernel as the `quiet` tool. The kernel keeps it on the companion's own row,
//! so a restart still knows about it, and every stimulus the host raises on its
//! own is checked against it before any hook hears it
//! ([core-concepts](docs/design/core-concepts.md) 3).

use crate::{
    clock::now_iso8601,
    error::{KernelError, KernelResult},
};
use ene_domain::id::CompanionId;
use ene_store::CoreStore;
use jiff::{SignedDuration, Timestamp, civil, tz::TimeZone};

/// How long "be quiet" lasts when the person names no deadline.
const DEFAULT_QUIET_SECS: i64 = 2 * 60 * 60;

/// What one `until` argument may look like, shown to the model when the one it
/// sent cannot be read.
const UNTIL_SHAPE: &str = "RFC 3339 の日時（例: 2026-01-02T21:00:00+09:00）か、ホストのタイムゾーンでの日時（例: 2026-01-02T21:00）";

/// The deadline one companion is quiet until, while it is still ahead.
pub(crate) async fn quiet_until(
    store: &CoreStore,
    companion_id: &CompanionId,
) -> Option<Timestamp> {
    let stored = store.get_companion(companion_id).await.ok().flatten()?;
    let until: Timestamp = stored.quiet_until?.parse().ok()?;
    (until > Timestamp::now()).then_some(until)
}

/// Whether one companion is being kept quiet right now.
pub(crate) async fn is_quiet(store: &CoreStore, companion_id: &CompanionId) -> bool {
    quiet_until(store, companion_id).await.is_some()
}

/// The deadline the person gets when they name none: two hours from now.
pub(crate) fn default_deadline(now: Timestamp) -> Timestamp {
    now + SignedDuration::from_secs(DEFAULT_QUIET_SECS)
}

/// The deadline one `until` argument names: an instant, or a local date-time
/// read on the person's own clock.
///
/// A deadline that has already passed, or one that cannot be read, is refused
/// with what to send instead: a quiet window that never starts would leave the
/// companion silent for the wrong reason.
pub(crate) fn deadline(until: &str, timezone: &str, now: Timestamp) -> KernelResult<Timestamp> {
    let at = match until.trim().parse::<Timestamp>() {
        Ok(at) => at,
        Err(_) => local_datetime(until.trim(), timezone)?,
    };
    if at <= now {
        return Err(KernelError::invalid(
            "until",
            format!(
                "`{until}` はもう過ぎています。これから先の時刻を、{UNTIL_SHAPE} で送ってください。"
            ),
        ));
    }
    Ok(at)
}

/// One local date-time without an offset, read in the host's own timezone.
fn local_datetime(until: &str, timezone: &str) -> KernelResult<Timestamp> {
    let local = until
        .parse::<civil::DateTime>()
        .map_err(|_| unreadable(until))?;
    let zone = TimeZone::get(timezone).map_err(|_| unreadable(until))?;
    local
        .to_zoned_datetime(zone)
        .map(|zoned| zoned.timestamp())
        .map_err(|_| unreadable(until))
}

/// The refusal of a deadline nobody can read.
fn unreadable(until: &str) -> KernelError {
    KernelError::invalid(
        "until",
        format!("`{until}` は時刻として読めません。{UNTIL_SHAPE} で送ってください。"),
    )
}

/// One deadline on the person's own clock, as the head reads it back.
pub(crate) fn show_in(timezone: &str, at: Timestamp) -> String {
    match TimeZone::get(timezone) {
        Ok(zone) => at.to_zoned_datetime(zone).to_string(),
        Err(_) => at.to_string(),
    }
}

/// Records the deadline on the companion's row, or clears it.
pub(crate) async fn set(
    store: &CoreStore,
    companion_id: &CompanionId,
    at: Option<Timestamp>,
) -> KernelResult<()> {
    store
        .set_quiet_until(
            companion_id,
            at.as_ref().map(Timestamp::to_string).as_deref(),
            &now_iso8601(),
        )
        .await?;
    Ok(())
}
