//! The host-wide settings: the IANA timezone the person's day is counted in,
//! and whether the host listens on the LAN directly.
//!
//! They are kept under `"host"` in `config.json` through [`SettingsStore`],
//! while validation lives here. The timezone is what every prompt reads for
//! "now", which is why an unknown name is refused instead of quietly replaced.

use crate::error::{KernelError, KernelResult};
use ene_protocol::http::{HostSettingsView, PutHostSettingsRequest};
use ene_store::settings::{HostSettingsData, SettingsStore};
use serde::{Deserialize, Serialize};

/// The settings every turn reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSettings {
    /// The IANA timezone the prompts show "now" in.
    pub timezone: String,
    /// Whether the host listens on the LAN directly (default off).
    #[serde(default)]
    pub lan_direct_enabled: bool,
}

impl Default for HostSettings {
    /// This machine's own timezone, and no LAN listener: a fresh host never
    /// opens a port until the person says so.
    fn default() -> Self {
        Self {
            timezone: system_timezone(),
            lan_direct_enabled: false,
        }
    }
}

impl HostSettings {
    /// The settings as the settings screen reads them, at `revision`.
    fn view(&self, revision: u64) -> HostSettingsView {
        HostSettingsView {
            timezone: self.timezone.clone(),
            lan_direct_enabled: self.lan_direct_enabled,
            revision,
        }
    }
}

/// The timezone this machine runs in, or `UTC` when it names none.
pub fn system_timezone() -> String {
    jiff::tz::TimeZone::system()
        .iana_name()
        .unwrap_or("UTC")
        .to_owned()
}

/// The saved settings, or their defaults while nothing was saved yet.
pub fn load(store: &SettingsStore) -> HostSettings {
    from_data(store.host_settings().0)
}

/// The saved settings with the revision a save must base on, read in one look
/// so the revision always belongs to the settings it is shown with.
pub fn view(store: &SettingsStore) -> HostSettingsView {
    let (data, revision) = store.host_settings();
    from_data(data).view(revision)
}

/// Validates and saves the settings, answering what was stored.
///
/// The write bases on `request.revision`, so a screen that was left open never
/// overwrites a change made since.
pub async fn save(
    store: &SettingsStore,
    request: PutHostSettingsRequest,
) -> KernelResult<HostSettingsView> {
    validate_timezone(&request.timezone)?;
    let settings = HostSettings {
        timezone: request.timezone,
        lan_direct_enabled: request.lan_direct_enabled,
    };
    let revision = store
        .put_host_settings(
            request.revision,
            HostSettingsData {
                timezone: Some(settings.timezone.clone()),
                lan_direct_enabled: settings.lan_direct_enabled,
            },
        )
        .await?;
    Ok(settings.view(revision))
}

fn from_data(data: HostSettingsData) -> HostSettings {
    let timezone = data
        .timezone
        .filter(|tz| !tz.trim().is_empty())
        .unwrap_or_else(system_timezone);
    HostSettings {
        timezone,
        lan_direct_enabled: data.lan_direct_enabled,
    }
}

/// Refuses a timezone name the IANA database does not know, naming the field:
/// schedules and quiet hours are read in it, so a typo would move the
/// companion's whole day.
pub fn validate_timezone(timezone: &str) -> KernelResult<()> {
    if timezone.trim().is_empty() {
        return Err(KernelError::invalid(
            "timezone",
            "a timezone name is required, such as Asia/Tokyo",
        ));
    }
    if jiff::tz::TimeZone::get(timezone).is_err() {
        return Err(KernelError::invalid(
            "timezone",
            format!("`{timezone}` is not an IANA timezone"),
        ));
    }
    Ok(())
}

/// Validates the settings a host is about to start with, so an invalid
/// `host.timezone` in `config.json` or an `ENE_*` override fails fast at
/// startup instead of surfacing later inside a prompt.
pub fn validate_startup(store: &SettingsStore) -> KernelResult<()> {
    if let Some(timezone) = store.host_settings().0.timezone.as_deref() {
        validate_timezone(timezone)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(timezone: &str, revision: u64) -> PutHostSettingsRequest {
        PutHostSettingsRequest {
            timezone: timezone.to_owned(),
            lan_direct_enabled: true,
            revision,
        }
    }

    #[test]
    fn a_fresh_host_answers_its_own_timezone_and_no_lan_listener() {
        let store = SettingsStore::memory();
        let current = view(&store);
        assert_eq!(current.revision, 0, "nothing is stored yet");
        assert!(!current.lan_direct_enabled);
        assert_ne!(current.timezone.trim(), "", "the machine names a timezone");
        assert_eq!(load(&store), HostSettings::default());
    }

    #[tokio::test]
    async fn a_saved_timezone_comes_back_at_its_new_revision() {
        let store = SettingsStore::memory();
        let saved = save(&store, request("Asia/Tokyo", 0))
            .await
            .expect("Tokyo is a timezone");
        assert_eq!(saved.revision, 1);
        assert!(saved.lan_direct_enabled);
        assert_eq!(view(&store).timezone, "Asia/Tokyo");
        assert_eq!(
            load(&store).timezone,
            "Asia/Tokyo",
            "the prompt reads the same settings"
        );
    }

    #[tokio::test]
    async fn an_unknown_timezone_is_refused_and_says_which_field() {
        let store = SettingsStore::memory();
        for bad in ["Mars/Olympus", "", "   "] {
            let error = save(&store, request(bad, 0))
                .await
                .expect_err("not a timezone");
            assert_eq!(error.reason, ene_domain::types::ErrorReason::InvalidInput);
            assert_eq!(error.field.as_deref(), Some("timezone"));
        }
        assert_eq!(view(&store).revision, 0, "nothing was written");
    }

    #[tokio::test]
    async fn a_save_based_on_a_moved_revision_is_refused() {
        let store = SettingsStore::memory();
        save(&store, request("Asia/Tokyo", 0)).await.expect("first");
        let moved = save(&store, request("Europe/Berlin", 0))
            .await
            .expect_err("someone saved first");
        assert_eq!(
            moved.reason,
            ene_domain::types::ErrorReason::ChangedElsewhere
        );
        let saved = save(&store, request("Europe/Berlin", 1))
            .await
            .expect("now");
        assert_eq!(saved.revision, 2);
        assert_eq!(view(&store).timezone, "Europe/Berlin");
    }

    #[test]
    fn startup_validation_accepts_a_missing_or_known_timezone_and_rejects_a_bad_one() {
        use ene_store::settings::AppConfig;

        let store_with = |timezone: Option<&str>| {
            let mut config = AppConfig::default();
            config.host.timezone = timezone.map(str::to_owned);
            SettingsStore::memory_with(config, timezone.is_some())
        };

        assert!(validate_startup(&store_with(None)).is_ok());
        assert!(validate_startup(&store_with(Some("Asia/Tokyo"))).is_ok());
        for bad in ["Mars/Olympus", ""] {
            let error = validate_startup(&store_with(Some(bad)))
                .expect_err("startup must refuse an invalid timezone");
            assert_eq!(error.reason, ene_domain::types::ErrorReason::InvalidInput);
            assert_eq!(error.field.as_deref(), Some("timezone"));
        }
    }
}
