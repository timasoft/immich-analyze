use immich_analyze::progress::Indicator;

#[test]
fn the_indicator_starts_empty_and_tracks_the_finish_message() {
    let indicator = Indicator::new(3, "All done");

    assert_eq!(indicator.total, 3);
    assert_eq!(indicator.current, 0);
    assert!(indicator.current_message.is_empty());
    assert_eq!(indicator.finish_message, "All done");
}

#[test]
fn counting_assets_updates_current_and_total() {
    let mut indicator = Indicator::new(4, "All done");

    indicator.set_message("processing asset 1");
    assert_eq!(indicator.current, 0);
    assert_eq!(indicator.current_message, "processing asset 1");

    indicator.inc();
    assert_eq!(indicator.current, 1);

    indicator.set_message_and_inc("finished asset 2");
    assert_eq!(indicator.current, 2);
    assert_eq!(indicator.current_message, "finished asset 2");

    indicator.set_message_and_inc("skipped asset 3");
    assert_eq!(indicator.current, 3);
    assert_eq!(indicator.total, 4, "the total never shrinks");
    assert_eq!(indicator.current_message, "skipped asset 3");
}

#[test]
fn counters_saturate_instead_of_overflowing() {
    let mut indicator = Indicator::new(u64::MAX, "All done");
    indicator.current = u64::MAX;

    indicator.inc();

    assert_eq!(indicator.current, u64::MAX);
}

use immich_analyze::progress::{MonitorCounter, MonitorOutcome, RateWindow, format_duration};
use std::time::{Duration, Instant};

#[test]
fn durations_are_formatted_for_people() {
    assert_eq!(format_duration(Duration::from_secs(42)), "42s");
    assert_eq!(format_duration(Duration::from_secs(1_742)), "29m 02s");
    assert_eq!(format_duration(Duration::from_mins(245)), "4h 05m");
    assert_eq!(format_duration(Duration::from_hours(51)), "2d 03h");
}

#[test]
fn the_eta_follows_the_recent_pace_not_the_whole_run() {
    let start = Instant::now();
    let mut rate = RateWindow::default();
    // A thousand instant skips, then analyses at 40 s each.
    for _ in 0..1_000_u32 {
        rate.record(start);
    }
    let mut now = start;
    for _ in 0..60_u32 {
        now += Duration::from_secs(40);
        rate.record(now);
    }

    assert_eq!(rate.per_item(now), Some(Duration::from_secs(40)));
    assert_eq!(rate.eta(10, now), Some(Duration::from_secs(400)));
}

#[test]
fn a_stall_since_the_last_completion_lengthens_the_eta() {
    let start = Instant::now();
    let mut rate = RateWindow::default();
    rate.record(start);
    rate.record(start + Duration::from_secs(10));

    let stalled = start + Duration::from_secs(100);
    assert_eq!(rate.per_item(stalled), Some(Duration::from_secs(100)));
}

#[test]
fn no_eta_before_two_completions() {
    let mut rate = RateWindow::default();
    assert_eq!(rate.eta(5, Instant::now()), None);
    rate.record(Instant::now());
    assert_eq!(rate.eta(5, Instant::now()), None);
}

#[test]
fn the_monitor_counter_logs_at_most_every_30_seconds_and_when_the_queue_empties() {
    let start = Instant::now();
    let mut counter = MonitorCounter::default();

    let first = counter.record(MonitorOutcome::Finished, 10, 0, start);
    assert_eq!(
        first.as_deref(),
        Some("Monitor: 10 waiting, 1 finished, 0 failed")
    );

    let soon = counter.record(MonitorOutcome::Failed, 9, 1, start + Duration::from_secs(5));
    assert_eq!(soon, None, "rate-limited");

    let later = counter
        .record(
            MonitorOutcome::Finished,
            8,
            1,
            start + Duration::from_secs(40),
        )
        .expect("due after 30 s");
    assert!(
        later.starts_with("Monitor: 8 waiting, 2 finished, 1 failed, 1 to retry (ETA: "),
        "{later}"
    );

    let empty = counter.record(
        MonitorOutcome::Finished,
        0,
        0,
        start + Duration::from_secs(41),
    );
    assert_eq!(
        empty.as_deref(),
        Some("Monitor: 0 waiting, 3 finished, 1 failed"),
        "always logged when the queue empties"
    );
    assert_eq!(counter.finished(), 3);
    assert_eq!(counter.failed(), 1);
}

#[test]
fn the_status_line_shows_human_eta_after_two_completions() {
    let mut indicator = Indicator::new(10, "All done");
    let start = indicator.start_time;
    indicator.current = 2;
    indicator.rate.record(start);
    indicator.rate.record(start + Duration::from_secs(30));

    let line = indicator.status_line(start + Duration::from_secs(30));
    assert_eq!(line, "[ 20%] 2/10 (30s, ETA: 4m 00s)");
}
