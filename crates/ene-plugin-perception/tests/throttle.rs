//! The pure frequency logic: tiers and per-companion overrides, the interval
//! doubling, the daily reset, the atomic spend and the repeat gate, all against
//! an injected clock and timezone.

use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_plugin_perception::{
    Budget, Budgets, CompanionOverrides, Frequency, Limits, ThrottleConfig, is_quiet_hour,
    text_hash,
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

/// Rules with quiet hours disabled (`start == end`).
fn limits(interval_minutes: u64, daily_cap: u32) -> Limits {
    Limits {
        interval: Duration::from_secs(interval_minutes * 60),
        daily_cap,
        quiet_hours_start: 0,
        quiet_hours_end: 0,
    }
}

fn companion(name: &str) -> CompanionId {
    CompanionId::from(name)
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
fn the_default_tier_is_normal_with_a_quiet_night() {
    let config = ThrottleConfig::default();
    let global = config.limits(None).expect("normal is not off");
    assert_eq!(global.interval, Duration::from_secs(60 * 60));
    assert_eq!(global.daily_cap, 8);
    assert_eq!((global.quiet_hours_start, global.quiet_hours_end), (23, 7));
}

#[test]
fn an_off_tier_is_no_limits_at_all_and_numbers_cannot_revive_it() {
    let mut config = ThrottleConfig {
        frequency: Frequency::Off,
        min_interval_minutes: Some(10),
        daily_limit: Some(50),
        ..ThrottleConfig::default()
    };
    assert_eq!(config.limits(None), None);

    // A row that changes only the numbers still follows the off tier.
    config.companions.insert(
        companion("ene"),
        CompanionOverrides {
            min_interval_minutes: Some(5),
            ..CompanionOverrides::default()
        },
    );
    assert_eq!(config.limits(Some(&companion("ene"))), None);
}

#[test]
fn a_companion_row_overrides_the_global_tier_and_its_quiet_hours() {
    let mut config = ThrottleConfig::default();
    config.companions.insert(
        companion("mio"),
        CompanionOverrides {
            frequency: Some(Frequency::High),
            min_interval_minutes: None,
            daily_limit: Some(2),
            quiet_hours_start: Some(1),
            quiet_hours_end: Some(5),
        },
    );

    let mio = config
        .limits(Some(&companion("mio")))
        .expect("high is not off");
    assert_eq!(mio.interval, Duration::from_secs(20 * 60));
    assert_eq!(mio.daily_cap, 2);
    assert_eq!((mio.quiet_hours_start, mio.quiet_hours_end), (1, 5));

    // `ene` has no row, so it keeps the global tier and quiet hours.
    let ene = config.limits(Some(&companion("ene"))).expect("normal");
    assert_eq!(ene.interval, Duration::from_secs(60 * 60));
    assert_eq!(ene.daily_cap, 8);
    assert_eq!((ene.quiet_hours_start, ene.quiet_hours_end), (23, 7));
}

#[test]
fn a_global_number_override_applies_to_every_companion() {
    let config = ThrottleConfig {
        min_interval_minutes: Some(15),
        daily_limit: Some(3),
        ..ThrottleConfig::default()
    };
    for scope in [None, Some(companion("ene"))] {
        let resolved = config.limits(scope.as_ref()).expect("normal");
        assert_eq!(resolved.interval, Duration::from_secs(15 * 60));
        assert_eq!(resolved.daily_cap, 3);
    }
}

#[test]
fn the_interval_doubles_for_each_unanswered_pass_and_stops_at_a_day() {
    let limits = limits(60, 20);
    assert_eq!(limits.interval_after(0), Duration::from_secs(60 * 60));
    assert_eq!(limits.interval_after(1), Duration::from_secs(2 * 60 * 60));
    assert_eq!(limits.interval_after(2), Duration::from_secs(4 * 60 * 60));
    assert_eq!(limits.interval_after(3), Duration::from_secs(8 * 60 * 60));
    assert_eq!(limits.interval_after(4), Duration::from_secs(16 * 60 * 60));
    assert_eq!(limits.interval_after(5), Duration::from_secs(24 * 60 * 60));
    assert_eq!(limits.interval_after(64), Duration::from_secs(24 * 60 * 60));
}

#[test]
fn a_pass_spends_the_interval_and_the_daily_count() {
    let limits = limits(60, 8);
    let mut budgets = Budgets::default();
    let t0 = ts("2026-01-15T00:00:00Z");
    let date = "2026-01-15";

    assert!(budgets.due(&limits, None, date, &t0), "the day is unspent");
    assert!(budgets.spend(&limits, None, date, &t0));
    assert!(!budgets.due(&limits, None, date, &t0), "the interval holds");
    assert!(
        !budgets.spend(&limits, None, date, &t0),
        "a second stimulus at the same instant spends nothing"
    );

    // The one pass went unanswered, so the next interval is two hours, not one.
    let half = plus_minutes(&t0, 30);
    assert!(!budgets.due(&limits, None, date, &half));
    let doubled = plus_minutes(&t0, 65);
    assert!(!budgets.due(&limits, None, date, &doubled));
    let after_doubling = plus_minutes(&t0, 121);
    assert!(
        budgets.spend(&limits, None, date, &after_doubling),
        "two hours after one unanswered pass"
    );
}

#[test]
fn a_full_daily_cap_waits_for_the_next_local_date() {
    let limits = limits(60, 1);
    let mut budgets = Budgets::default();
    let t0 = ts("2026-01-15T00:00:00Z");
    assert!(budgets.spend(&limits, None, "2026-01-15", &t0));

    // A day and ten minutes on, so only the cap can still hold the budget.
    let next_day = ts("2026-01-16T00:10:00Z");
    assert!(
        !budgets.due(&limits, None, "2026-01-15", &next_day),
        "one pass is this local day's cap"
    );
    assert!(
        budgets.due(&limits, None, "2026-01-16", &next_day),
        "the next local date resets the count"
    );
}

#[test]
fn a_clock_set_back_does_not_silence_a_companion() {
    let limits = limits(60, 8);
    let mut budgets = Budgets::default();
    assert!(budgets.spend(&limits, None, "2027-01-15", &ts("2027-01-15T00:00:00Z")));
    assert!(budgets.due(&limits, None, "2026-01-15", &ts("2026-01-15T00:00:00Z")));
}

#[test]
fn each_companion_spends_its_own_budget() {
    let limits = limits(60, 8);
    let mut budgets = Budgets::default();
    let ene = companion("ene");
    let mio = companion("mio");
    let t0 = ts("2026-01-15T00:00:00Z");
    let date = "2026-01-15";

    assert!(budgets.spend(&limits, Some(&ene), date, &t0));
    assert!(
        budgets.spend(&limits, Some(&mio), date, &t0),
        "one companion speaking never mutes another"
    );
    assert!(!budgets.due(&limits, Some(&ene), date, &t0));
    assert!(!budgets.due(&limits, Some(&mio), date, &t0));
}

#[test]
fn the_daily_count_follows_the_local_date_of_the_host_timezone() {
    let limits = limits(60, 1);
    let tokyo = tz("Asia/Tokyo");
    let mut budgets = Budgets::default();
    let (hour, date) =
        ene_plugin_perception::local_hour_and_date(&ts("2026-01-15T00:30:00Z"), &tokyo);
    assert_eq!(hour, 9);
    assert_eq!(date, "2026-01-15");
    assert!(budgets.spend(&limits, None, &date, &ts("2026-01-15T00:30:00Z")));

    // 00:30 JST on Jan 16 is still Jan 15 in UTC: the Tokyo date moved on, so
    // the budget resets there and not at the UTC midnight.
    let (_, next_date) =
        ene_plugin_perception::local_hour_and_date(&ts("2026-01-15T15:30:00Z"), &tokyo);
    assert_eq!(next_date, "2026-01-16");
    assert!(budgets.due(&limits, None, &next_date, &ts("2026-01-15T15:30:00Z")));
}

#[test]
fn a_reset_answers_only_the_budgets_it_changed() {
    let limits = limits(60, 8);
    let mut budgets = Budgets::default();
    let ene = companion("ene");
    let mio = companion("mio");
    let t0 = ts("2026-01-15T00:00:00Z");
    let date = "2026-01-15";
    budgets.spend(&limits, Some(&ene), date, &t0);
    budgets.spend(&limits, Some(&mio), date, &t0);

    assert_eq!(
        budgets.reset_unanswered(Some(&mio)),
        vec![Some(mio.clone())],
        "only the companion the person spoke to"
    );
    assert!(
        budgets.reset_unanswered(Some(&mio)).is_empty(),
        "nothing to reset any more"
    );
    assert_eq!(
        budgets.reset_unanswered(None),
        vec![Some(ene)],
        "a stimulus with no target resets every companion that has a streak"
    );
}

#[test]
fn the_repeat_gate_holds_one_hash_per_companion_for_ten_minutes() {
    let mut budgets = Budgets::default();
    let ene = companion("ene");
    let t0 = ts("2026-01-15T00:00:00Z");
    let hash = text_hash("the same window title");

    assert!(
        !budgets.is_repeat(Some(&ene), hash, &t0),
        "nothing seen yet"
    );
    budgets.remember_triage(Some(&ene), hash, &t0);
    assert!(budgets.is_repeat(Some(&ene), hash, &plus_minutes(&t0, 5)));
    assert!(
        budgets.is_repeat(Some(&ene), hash, &plus_minutes(&t0, 9)),
        "still inside the ten minutes"
    );
    assert!(
        !budgets.is_repeat(Some(&ene), hash, &plus_minutes(&t0, 11)),
        "the window has passed"
    );
    assert!(
        !budgets.is_repeat(None, hash, &t0),
        "another companion never sees the hash"
    );
    assert_ne!(text_hash("a window title"), hash);
}

#[test]
fn a_restored_budget_continues_where_it_stopped_and_forgetting_drops_it() {
    let limits = limits(60, 8);
    let budgets = Budgets::default();
    let ene = companion("ene");
    let t0 = ts("2026-01-15T00:00:00Z");
    let date = "2026-01-15";

    let mut restored = Budgets::default();
    restored.restore(
        Some(ene.clone()),
        Budget {
            last_pass: Some(t0.as_second()),
            day: Some(date.to_owned()),
            daily_count: 3,
            unanswered: 2,
        },
    );
    assert!(
        !restored.due(&limits, Some(&ene), date, &plus_minutes(&t0, 61)),
        "the restored pass and its doubling still hold"
    );
    assert_eq!(
        restored.record(Some(&ene)).map(|budget| budget.daily_count),
        Some(3)
    );

    restored.forget(&ene);
    assert!(restored.record(Some(&ene)).is_none());
    assert!(restored.due(&limits, Some(&ene), date, &t0));
    assert!(budgets.due(&limits, Some(&ene), date, &t0));
}
