//! The per-day usage counters.

mod support;

use ene_store::CoreStore;
use ene_store::usage::UsageRow;
use support::TestResult;

fn increment(day: &str, calls: u64, cost_usd: Option<f64>, estimated: bool) -> UsageRow {
    UsageRow {
        calls,
        input_tokens: calls * 10,
        output_tokens: calls * 5,
        cost_usd,
        cost_is_estimate: estimated,
        ..support::usage_row(day)
    }
}

#[tokio::test]
async fn increments_sum_onto_one_row() -> TestResult {
    let store = CoreStore::open_in_memory().await?;
    store
        .record_usage(&increment("2026-01-01", 2, Some(0.02), false))
        .await?;
    store
        .record_usage(&increment("2026-01-01", 3, Some(0.03), true))
        .await?;
    store
        .record_usage(&increment("2026-01-02", 1, None, false))
        .await?;
    let rows = store.query_usage(None, None).await?;
    assert_eq!(rows.len(), 2);
    let first = &rows[0];
    assert_eq!(first.day, "2026-01-01");
    assert_eq!(first.calls, 5);
    assert_eq!(first.input_tokens, 50);
    assert_eq!(first.output_tokens, 25);
    assert_eq!(first.cost_usd, Some(0.05));
    assert!(first.cost_is_estimate);
    assert_eq!(rows[1].cost_usd, None);
    assert!(!rows[1].cost_is_estimate);

    store
        .record_usage(&increment("2026-01-03", 1, None, false))
        .await?;
    assert_eq!(store.query_usage(None, None).await?.len(), 3);
    assert_eq!(
        store
            .query_usage(Some("2026-01-02"), Some("2026-01-03"))
            .await?
            .len(),
        2
    );
    assert_eq!(store.query_usage(Some("2026-01-04"), None).await?.len(), 0);
    Ok(())
}
