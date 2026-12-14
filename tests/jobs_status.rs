//! Tests for the `GET /api/jobs` payload used by the Smart Search wait.

use immich_analyze::immich_api::JobsStatus;

#[test]
fn parses_smart_search_counts_and_ignores_other_queues() {
    let payload = r#"{
        "smartSearch": {
            "jobCounts": { "active": 2, "completed": 10, "failed": 0, "delayed": 0, "waiting": 5, "paused": 0 },
            "queueStatus": { "isActive": true, "isPaused": false }
        },
        "thumbnailGeneration": {
            "jobCounts": { "active": 0, "completed": 1, "failed": 0, "delayed": 0, "waiting": 0, "paused": 0 },
            "queueStatus": { "isActive": false, "isPaused": false }
        }
    }"#;

    let jobs: JobsStatus = serde_json::from_str(payload).expect("valid jobs payload");

    assert_eq!(jobs.smart_search.job_counts.active, 2);
    assert_eq!(jobs.smart_search.job_counts.waiting, 5);
}

#[test]
fn missing_counts_default_to_zero() {
    let payload = r#"{ "smartSearch": { "jobCounts": {} } }"#;

    let jobs: JobsStatus = serde_json::from_str(payload).expect("valid jobs payload");

    assert_eq!(jobs.smart_search.job_counts.active, 0);
    assert_eq!(jobs.smart_search.job_counts.waiting, 0);
}
