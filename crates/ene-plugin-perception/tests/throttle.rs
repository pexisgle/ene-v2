//! Throttle behavior: dedup windows, frequency intervals and daily caps, the
//! per-companion budgets behind them, and IANA-timezone quiet hours, all
//! against an injected clock.

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_plugin_perception::{
    Frequency, ThrottleConfig, ThrottleDecision, ThrottleState, ThrottleSubject, evaluate,
    is_quiet_hour,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;

fn ts(text: &str) -> Timestamp {
    match text.parse() {
        Ok(timestamp) => timestamp,
        Err(error) => panic!("bad timestamp {text}: {error}"),
    }
}

fn tz(name: &str) -> TimeZone {
    match TimeZone::get(name) {
        Ok(zone) => zone,
        Err(error) => panic!("bad timezone {name}: {error}"),
    }
}

fn plus_minutes(now: &Timestamp, minutes: i64) -> Timestamp {
    match now.checked_add(jiff::Span::new().minutes(minutes)) {
        Ok(later) => later,
        Err(error) => panic!("span add failed: {error}"),
    }
}

/// A config with quiet hours disabled (`start == end`) and a 60 s dedup window.
fn config(frequency: Frequency) -> ThrottleConfig {
    ThrottleConfig {
        frequency,
        quiet_hours_start: 0,
        quiet_hours_end: 0,
        dedup_window_seconds: 60,
    }
}

/// One stimulus for `companion` at `now`, read in `timezone`.
fn subject<'a>(
    companion: Option<&'a CompanionId>,
    kind: StimulusKind,
    key: &'a str,
    now: &'a Timestamp,
    timezone: &'a TimeZone,
) -> ThrottleSubject<'a> {
    ThrottleSubject {
        companion,
        kind,
        dedup_key: key,
        now,
        timezone,
    }
}

/// One stimulus of a host with a single, unnamed budget, read in UTC.
fn decide(
    config: &ThrottleConfig,
    state: &mut ThrottleState,
    kind: StimulusKind,
    key: &str,
    now: &Timestamp,
) -> ThrottleDecision {
    let utc = tz("UTC");
    evaluate(config, state, &subject(None, kind, key, now, &utc))
}

#[test]
fn quiet_hour_windows_wrap_and_disable() {
    // Wrapping window 23..7.
    assert!(is_quiet_hour(23, 23, 7));
    assert!(is_quiet_hour(0, 23, 7));
    assert!(is_quiet_hour(6, 23, 7));
    assert!(!is_quiet_hour(7, 23, 7));
    assert!(!is_quiet_hour(12, 23, 7));
    assert!(!is_quiet_hour(22, 23, 7));
    // Same-day window 1..5.
    assert!(!is_quiet_hour(0, 1, 5));
    assert!(is_quiet_hour(1, 1, 5));
    assert!(is_quiet_hour(4, 1, 5));
    assert!(!is_quiet_hour(5, 1, 5));
    // start == end disables quiet hours.
    assert!(!is_quiet_hour(3, 5, 5));
    assert!(!is_quiet_hour(0, 0, 0));
}

#[test]
fn frequency_off_drops_everything() {
    let mut state = ThrottleState::default();
    let now = ts("2026-01-15T12:00:00Z");
    let decision = decide(
        &config(Frequency::Off),
        &mut state,
        StimulusKind::PresenceObservation,
        "k",
        &now,
    );
    assert_eq!(decision, ThrottleDecision::Drop);
}

#[test]
fn identical_stimuli_dedup_inside_the_window_only() {
    let mut config = config(Frequency::High);
    config.dedup_window_seconds = 3600;
    let mut state = ThrottleState::default();
    let t0 = ts("2026-01-15T00:00:00Z");

    let first = decide(&config, &mut state, StimulusKind::NodeEvent, "a", &t0);
    assert_eq!(first, ThrottleDecision::Allow);

    // 30 minutes later the interval has passed, but the dedup window (1 h)
    // still holds the identical key.
    let later = plus_minutes(&t0, 30);
    let dup = decide(&config, &mut state, StimulusKind::NodeEvent, "a", &later);
    assert_eq!(dup, ThrottleDecision::Drop);
    // A different key passes at the same instant.
    let other = decide(&config, &mut state, StimulusKind::NodeEvent, "b", &later);
    assert_eq!(other, ThrottleDecision::Allow);

    // After the window the same key passes again.
    let much_later = plus_minutes(&t0, 61);
    let again = decide(
        &config,
        &mut state,
        StimulusKind::NodeEvent,
        "a",
        &much_later,
    );
    assert_eq!(again, ThrottleDecision::Allow);
}

#[test]
fn the_minimum_interval_gates_proactive_stimuli() {
    let config = config(Frequency::Normal);
    let mut state = ThrottleState::default();
    let t0 = ts("2026-01-15T00:00:00Z");

    let first = decide(&config, &mut state, StimulusKind::NodeEvent, "a", &t0);
    assert_eq!(first, ThrottleDecision::Allow);

    let half_hour = plus_minutes(&t0, 30);
    let too_soon = decide(
        &config,
        &mut state,
        StimulusKind::NodeEvent,
        "b",
        &half_hour,
    );
    assert_eq!(too_soon, ThrottleDecision::Drop);

    let after_interval = plus_minutes(&t0, 61);
    let allowed = decide(
        &config,
        &mut state,
        StimulusKind::NodeEvent,
        "b",
        &after_interval,
    );
    assert_eq!(allowed, ThrottleDecision::Allow);
}

#[test]
fn the_daily_cap_resets_on_the_next_local_date() {
    let config = config(Frequency::High);
    let mut state = ThrottleState::default();
    let t0 = ts("2026-01-15T00:00:00Z");

    // 20 allows, spaced past the 20 minute interval.
    for index in 0..20 {
        let now = plus_minutes(&t0, index * 21);
        let key = format!("k{index}");
        let decision = decide(&config, &mut state, StimulusKind::NodeEvent, &key, &now);
        assert_eq!(decision, ThrottleDecision::Allow, "stimulus {index}");
    }
    // The 21st of the same local day hits the cap.
    let cap = plus_minutes(&t0, 20 * 21);
    let capped = decide(&config, &mut state, StimulusKind::NodeEvent, "k20", &cap);
    assert_eq!(capped, ThrottleDecision::Drop);

    // The next local date resets the counter.
    let next_day = ts("2026-01-16T00:00:00Z");
    let fresh = decide(
        &config,
        &mut state,
        StimulusKind::NodeEvent,
        "k100",
        &next_day,
    );
    assert_eq!(fresh, ThrottleDecision::Allow);
}

#[test]
fn each_companion_spends_its_own_interval_and_daily_budget() {
    let config = config(Frequency::Low);
    let tokyo = tz("Asia/Tokyo");
    let mut state = ThrottleState::default();
    let ene = CompanionId::from("ene");
    let mio = CompanionId::from("mio");
    let t0 = ts("2026-01-15T00:00:00Z");

    /// One stimulus of `companion`, whose dedup key names it, as the plugin's own
    /// `(kind, target, text)` key does.
    fn spoke(
        config: &ThrottleConfig,
        state: &mut ThrottleState,
        companion: &CompanionId,
        text: &str,
        now: &Timestamp,
        tokyo: &TimeZone,
    ) -> ThrottleDecision {
        let key = format!("NodeEvent|{companion}|{text}");
        evaluate(
            config,
            state,
            &subject(Some(companion), StimulusKind::NodeEvent, &key, now, tokyo),
        )
    }

    // The first stimulus of the day passes for both companions.
    for companion in [&ene, &mio] {
        assert_eq!(
            spoke(&config, &mut state, companion, "こんにちは", &t0, &tokyo),
            ThrottleDecision::Allow,
            "{companion} speaks on its own budget"
        );
    }

    // Half an hour later each companion is still inside its own three-hour
    // interval, so neither may speak again.
    let later = plus_minutes(&t0, 30);
    for companion in [&ene, &mio] {
        assert_eq!(
            spoke(&config, &mut state, companion, "まだいます", &later, &tokyo),
            ThrottleDecision::Drop,
            "{companion} waits out its own interval"
        );
    }

    // Three hours on, `ene` spends another of its day's three.
    let third = plus_minutes(&t0, 180);
    assert_eq!(
        spoke(&config, &mut state, &ene, "星がきれい", &third, &tokyo),
        ThrottleDecision::Allow,
        "ene's second pass of the day"
    );
    let fourth = plus_minutes(&t0, 360);
    assert_eq!(
        spoke(&config, &mut state, &ene, "そろそろ寝よう", &fourth, &tokyo),
        ThrottleDecision::Allow,
        "ene's third and last pass of the day"
    );

    // Every later attempt is a full interval after the last one, so only `ene`'s
    // own daily cap can be what drops it.
    for minutes in [540, 720] {
        let now = plus_minutes(&t0, minutes);
        assert_eq!(
            spoke(&config, &mut state, &ene, "また話したい", &now, &tokyo),
            ThrottleDecision::Drop,
            "ene is capped for the rest of its day at {minutes} minutes"
        );
    }

    // `mio`, whose own budget is untouched, still has two left.
    let mio_still = spoke(&config, &mut state, &mio, "星がきれい", &third, &tokyo);
    assert_eq!(
        mio_still,
        ThrottleDecision::Allow,
        "one companion reaching its cap never mutes another"
    );
}

#[test]
fn the_daily_counter_follows_the_host_timezone_date() {
    let config = config(Frequency::Low);
    let tokyo = tz("Asia/Tokyo");
    let mut state = ThrottleState::default();

    // Three allows on Jan 15 in Tokyo (09:30, 12:30, 15:30 JST).
    for (index, utc) in [
        "2026-01-15T00:30:00Z",
        "2026-01-15T03:30:00Z",
        "2026-01-15T06:30:00Z",
    ]
    .iter()
    .enumerate()
    {
        let key = format!("k{index}");
        let decision = evaluate(
            &config,
            &mut state,
            &subject(None, StimulusKind::NodeEvent, &key, &ts(utc), &tokyo),
        );
        assert_eq!(decision, ThrottleDecision::Allow, "stimulus {index}");
    }
    // A fourth the same Tokyo day hits the cap of 3.
    let capped = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::NodeEvent,
            "k3",
            &ts("2026-01-15T09:30:00Z"),
            &tokyo,
        ),
    );
    assert_eq!(capped, ThrottleDecision::Drop);

    // 00:30 JST on Jan 16 is still Jan 15 in UTC: the Tokyo date moved on,
    // so the counter resets there and not at the UTC midnight.
    let next_tokyo_day = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::NodeEvent,
            "k4",
            &ts("2026-01-15T15:30:00Z"),
            &tokyo,
        ),
    );
    assert_eq!(next_tokyo_day, ThrottleDecision::Allow);
}

#[test]
fn quiet_hours_drop_time_idle_and_tag_observations_in_tokyo() {
    let mut config = config(Frequency::Normal);
    config.quiet_hours_start = 23;
    config.quiet_hours_end = 7;
    let tokyo = tz("Asia/Tokyo");

    // 23:30 JST: inside the wrapping window.
    let late = ts("2026-01-15T14:30:00Z");
    let mut state = ThrottleState::default();
    let idle = evaluate(
        &config,
        &mut state,
        &subject(None, StimulusKind::TimeIdle, "idle", &late, &tokyo),
    );
    assert_eq!(idle, ThrottleDecision::Drop);
    let observation = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::PresenceObservation,
            "obs",
            &late,
            &tokyo,
        ),
    );
    assert_eq!(observation, ThrottleDecision::QuietHours);

    // 00:30 JST the next day: still quiet.
    let after_midnight = ts("2026-01-15T15:30:00Z");
    let mut state = ThrottleState::default();
    let night = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::NodeEvent,
            "node",
            &after_midnight,
            &tokyo,
        ),
    );
    assert_eq!(night, ThrottleDecision::QuietHours);

    // 06:30 JST: still quiet; 07:30 JST: the window has ended.
    let early = ts("2026-01-14T21:30:00Z");
    let mut state = ThrottleState::default();
    let before_end = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::PresenceObservation,
            "obs",
            &early,
            &tokyo,
        ),
    );
    assert_eq!(before_end, ThrottleDecision::QuietHours);
    let morning = ts("2026-01-14T22:30:00Z");
    let mut state = ThrottleState::default();
    let after_end = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::PresenceObservation,
            "obs",
            &morning,
            &tokyo,
        ),
    );
    assert_eq!(after_end, ThrottleDecision::Allow);
}

#[test]
fn the_same_instant_is_not_quiet_in_utc() {
    let mut config = config(Frequency::Normal);
    config.quiet_hours_start = 23;
    config.quiet_hours_end = 7;
    let utc = tz("UTC");

    // 14:30 UTC is 23:30 in Tokyo: quiet there, ordinary hours here.
    let now = ts("2026-01-15T14:30:00Z");
    let mut state = ThrottleState::default();
    let decision = evaluate(
        &config,
        &mut state,
        &subject(None, StimulusKind::PresenceObservation, "obs", &now, &utc),
    );
    assert_eq!(decision, ThrottleDecision::Allow);
}

#[test]
fn same_day_quiet_windows_apply() {
    let mut config = config(Frequency::Normal);
    config.quiet_hours_start = 1;
    config.quiet_hours_end = 5;
    let utc = tz("UTC");

    let mut state = ThrottleState::default();
    let at_three = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::NodeEvent,
            "n",
            &ts("2026-01-15T03:00:00Z"),
            &utc,
        ),
    );
    assert_eq!(at_three, ThrottleDecision::QuietHours);

    let mut state = ThrottleState::default();
    let at_noon = evaluate(
        &config,
        &mut state,
        &subject(
            None,
            StimulusKind::NodeEvent,
            "n",
            &ts("2026-01-15T12:00:00Z"),
            &utc,
        ),
    );
    assert_eq!(at_noon, ThrottleDecision::Allow);
}
