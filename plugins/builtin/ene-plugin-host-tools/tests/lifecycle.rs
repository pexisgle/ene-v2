//! A deleted companion takes its schedules with it, so nothing is ever delivered
//! to a companion that no longer exists.

mod common;

use ene_domain::id::CompanionId;
use ene_plugin_abi::hooks::OnCompanionDeletedInput;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;

use common::{dyn_context, initialized_plugin, one_shot, with_timezone};

#[tokio::test]
async fn a_deleted_companion_leaves_no_schedules_behind() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let now: Timestamp = "2026-01-15T12:00:00Z".parse()?;
    for (id, companion) in [
        ("gone-1", Some("ene")),
        ("gone-2", Some("ene")),
        ("other-1", Some("other")),
        ("shared", None),
    ] {
        let bound = NewSchedule {
            companion_id: companion.map(CompanionId::from),
            ..one_shot(id, "2026-01-16T09:00:00Z")
        };
        schedule::save_schedule(&context, bound, now).await?;
    }

    initialized_plugin(&host)
        .await?
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?
        .on_companion_deleted(OnCompanionDeletedInput {
            companion_id: CompanionId::from("ene"),
        })
        .await?;

    assert!(
        host.get("schedule/gone-1").is_none() && host.get("schedule/gone-2").is_none(),
        "nothing of the deleted companion is left: {:?}",
        host.keys()
    );
    assert!(
        host.get("schedule/other-1").is_some(),
        "another companion keeps its own"
    );
    assert!(
        host.get("schedule/shared").is_some(),
        "a host-wide schedule is not one companion's"
    );

    // Nothing fires for the deleted companion either.
    let due: Timestamp = "2026-01-16T09:00:00Z".parse()?;
    assert_eq!(schedule::check_due_at(&context, due).await?, 2);
    let delivered: Vec<String> = host
        .emitted()
        .iter()
        .filter_map(|stimulus| {
            stimulus
                .metadata
                .get("schedule_id")?
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        delivered,
        ["other-1", "shared"],
        "a deleted companion is never asked again"
    );
    Ok(())
}
