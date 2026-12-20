use nanna::leases::{Lease, LeaseName};
use nanna::task::Task;
use serde_json::{json, Value};

fn round_trip<T: serde::de::DeserializeOwned + serde::Serialize>(value: &Value) -> Value {
    serde_json::to_value(serde_json::from_value::<T>(value.clone()).unwrap()).unwrap()
}

fn lease(acquired_at: &str, until: &str) -> Value {
    json!({
        "name": LeaseName::deploy("o/r", "prod"),
        "holder": "agent",
        "acquired_at": acquired_at,
        "until": until,
        "token": "tok"
    })
}

fn task(created_at: &str, not_before: &str) -> Value {
    json!({
        "id": "t-1",
        "description": "d",
        "repo_path": "/repo",
        "branch": "main",
        "model": "m",
        "status": { "status": "Pending" },
        "created_at": created_at,
        "last_updated_at": created_at,
        "ttl_ms": null,
        "not_before": not_before,
        "identity_hint": null,
        "origin": null
    })
}

#[test]
fn lease_timestamps_keep_their_stored_form() {
    let stored = lease("2026-09-24T12:00:00Z", "2026-09-24T13:00:00.123456789Z");
    assert_eq!(round_trip::<Lease>(&stored), stored);
}

#[test]
fn task_timestamps_keep_their_stored_form() {
    let stored = task("2026-09-24T12:00:00.000001Z", "2026-09-28T08:00:00Z");
    assert_eq!(round_trip::<Task>(&stored), stored);
}

#[test]
fn offset_and_padded_fraction_forms_still_load() {
    let loaded = round_trip::<Lease>(&lease(
        "2026-09-24T14:00:00+02:00",
        "2026-09-24T13:00:00.500Z",
    ));
    assert_eq!(loaded["acquired_at"], "2026-09-24T12:00:00Z");
    assert!(loaded["until"]
        .as_str()
        .unwrap()
        .starts_with("2026-09-24T13:00:00.5"));
}

#[test]
fn observability_json_keeps_the_numeric_utc_offset() {
    let stored = lease("2026-09-24T12:00:00Z", "2026-09-24T13:00:00Z");
    let loaded: Lease = serde_json::from_value(stored).unwrap();
    let shown = loaded.to_json();
    assert_eq!(shown["acquired_at"], "2026-09-24T12:00:00+00:00");
    assert_eq!(shown["until"], "2026-09-24T13:00:00+00:00");
}
