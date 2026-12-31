//! The clock, in one place so a test can read what the kernel wrote.

use jiff::{Timestamp, tz::TimeZone};

/// Now, as an ISO 8601 instant.
pub fn now_iso8601() -> String {
    Timestamp::now().to_string()
}

/// Now, in one IANA timezone, with its offset: what the prompt shows the
/// model so "now" means the person's own clock, not UTC.
///
/// A timezone name this build does not know falls back to the UTC instant
/// rather than to nothing.
pub fn now_in_timezone(timezone: &str) -> String {
    match TimeZone::get(timezone) {
        Ok(zone) => Timestamp::now().to_zoned_datetime(zone).to_string(),
        Err(_) => now_iso8601(),
    }
}

/// Today's date as an ISO date (`YYYY-MM-DD`), counted in UTC so a usage row
/// never lands on two days at once.
pub fn today() -> String {
    let now = now_iso8601();
    now.get(..10).unwrap_or(now.as_str()).to_owned()
}

/// Now, as unix milliseconds: what the history epoch starts from, so a restart
/// moves it on without a migration.
pub fn now_millis() -> u64 {
    u64::try_from(Timestamp::now().as_millisecond()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timestamp_and_day_are_iso_shaped() {
        let now = now_iso8601();
        assert!(now.len() >= 20, "{now}");
        assert!(now.contains('T'), "{now}");
        let day = today();
        assert_eq!(day.len(), 10, "{day}");
        assert_eq!(day.chars().filter(|c| *c == '-').count(), 2, "{day}");
        assert!(day.starts_with(&now[..4]), "{day} vs {now}");
    }

    #[test]
    fn a_local_instant_carries_its_offset_and_a_bad_zone_does_not_panic() {
        let tokyo = now_in_timezone("Asia/Tokyo");
        assert!(tokyo.contains("+09:00"), "{tokyo}");
        assert!(tokyo.contains("[Asia/Tokyo]"), "{tokyo}");

        let utc = now_in_timezone("UTC");
        assert!(utc.contains("+00:00"), "{utc}");

        let unknown = now_in_timezone("Mars/Olympus");
        assert!(unknown.len() >= 20 && unknown.contains('T'), "{unknown}");
    }
}
