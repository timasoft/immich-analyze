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

use chrono::{Local, TimeZone as _};
use immich_analyze::{
    asset_processing::skipped_not_listed_note,
    progress::{
        IDLE_HEARTBEAT_INTERVAL, MonitorBurst, RateWindow, format_duration, next_check_after,
        next_idle_line_at,
    },
};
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
fn the_status_line_shows_human_eta_after_two_completions() {
    let mut indicator = Indicator::new(10, "All done");
    let start = indicator.start_time;
    indicator.current = 2;
    indicator.rate.record(start);
    indicator.rate.record(start + Duration::from_secs(30));

    let line = indicator.status_line(start + Duration::from_secs(30));
    assert_eq!(line, "[ 20%] 2/10 (30s, ETA: 4m 00s)");
}

#[test]
fn a_labeled_status_line_is_prefixed() {
    let mut indicator = immich_analyze::progress::Indicator::new(5, "done").with_label("Monitor");
    let start = indicator.start_time;
    indicator.current = 2;
    assert_eq!(
        indicator.status_line(start + Duration::from_secs(5)),
        "Monitor [ 40%] 2/5 (5s, ETA: …)"
    );
}

#[test]
fn the_total_grows_with_work_that_arrives_while_counting() {
    let mut indicator = immich_analyze::progress::Indicator::new(2, "done");
    indicator.add_total(3);
    assert_eq!(indicator.total, 5);
}

fn evening(hour: u32, minute: u32, second: u32) -> chrono::DateTime<Local> {
    Local
        .with_ymd_and_hms(2026, 12, 6, hour, minute, second)
        .single()
        .expect("unambiguous local time")
}

#[test]
fn a_monitor_burst_counts_x_of_y_and_resets_when_the_queue_empties() {
    let now = Instant::now();
    let mut progress = MonitorBurst::new(10);
    assert!(progress.burst().is_none(), "idle at startup");

    progress.add(2);
    assert_eq!(progress.burst().map(|burst| burst.total), Some(2));
    assert_eq!(
        progress.finish_one("Skipped: a", false, now, evening(19, 54, 0)),
        None
    );

    // An upload arriving mid-burst raises the total instead of starting over.
    progress.add(1);
    let burst = progress.burst().expect("still counting");
    assert_eq!((burst.current, burst.total), (1, 3));
    assert_eq!(
        burst.status_line(burst.start_time),
        "Monitor [ 33%] 1/3 (0s, ETA: …)"
    );

    assert_eq!(
        progress.finish_one(
            "Finished processing: b (took 40s)",
            false,
            now,
            evening(19, 54, 30)
        ),
        None
    );
    progress.set_next_check(evening(19, 55, 10));
    let caught_up = progress
        .finish_one(
            "Error processing c: timeout",
            false,
            now,
            evening(19, 55, 5),
        )
        .expect("the last asset ends the burst");
    assert_eq!(
        caught_up,
        "Monitor: all caught up, waiting for new uploads (checking every 10s, next check at 19:55:10; next log update at 20:55:10)"
    );
    assert!(progress.burst().is_none(), "reset for the next burst");

    progress.add(4);
    let next = progress.burst().expect("a new burst");
    assert_eq!((next.current, next.total), (0, 4));
}

#[test]
fn the_idle_heartbeat_repeats_hourly_and_never_during_a_burst() {
    let start = Instant::now();
    let mut progress = MonitorBurst::new(30);

    assert_eq!(
        progress.idle_heartbeat(start, evening(20, 0, 0)),
        None,
        "idling starts now"
    );
    assert_eq!(
        progress.idle_heartbeat(start + Duration::from_mins(1), evening(20, 1, 0)),
        None
    );

    let hour = start + IDLE_HEARTBEAT_INTERVAL;
    progress.set_next_check(evening(21, 0, 30));
    assert_eq!(
        progress.idle_heartbeat(hour, evening(21, 0, 0)).as_deref(),
        Some(
            "Monitor: idle, no new uploads for 1h 00m; still watching (checking every 30s, next check at 21:00:30; next log update at 22:00:00)"
        )
    );
    assert_eq!(
        progress.idle_heartbeat(hour + Duration::from_mins(1), evening(21, 1, 0)),
        None,
        "not again until another hour has passed"
    );
    let two_hours = hour + IDLE_HEARTBEAT_INTERVAL;
    assert!(
        progress
            .idle_heartbeat(two_hours, evening(22, 0, 0))
            .is_some_and(|line| line.contains("no new uploads for 2h 00m")),
        "counts from when idling began"
    );

    progress.add(1);
    assert_eq!(
        progress.idle_heartbeat(two_hours + IDLE_HEARTBEAT_INTERVAL, evening(23, 0, 0)),
        None,
        "busy"
    );
    let done = two_hours + Duration::from_secs(5);
    assert!(
        progress
            .finish_one("Skipped: x", false, done, evening(22, 0, 5))
            .is_some()
    );
    assert_eq!(
        progress.idle_heartbeat(done + Duration::from_mins(1), evening(22, 1, 5)),
        None,
        "the waiting line just went out"
    );
}

#[test]
fn the_next_log_update_is_the_first_poll_an_hour_later() {
    // A 10-minute interval lined up with the hour: the poll exactly an hour later.
    assert_eq!(
        next_idle_line_at(evening(16, 34, 53), evening(16, 44, 53), 600),
        evening(17, 34, 53)
    );
    // Logged between polls (end of a burst): the first poll at least an hour later.
    assert_eq!(
        next_idle_line_at(evening(16, 40, 0), evening(16, 44, 53), 600),
        evening(17, 44, 53)
    );
    // A short interval lands within seconds of the hour.
    assert_eq!(
        next_idle_line_at(evening(19, 55, 5), evening(19, 55, 10), 10),
        evening(20, 55, 10)
    );
    // A poll interval longer than an hour: the very next poll.
    assert_eq!(
        next_idle_line_at(evening(16, 0, 0), evening(18, 0, 0), 7200),
        evening(18, 0, 0)
    );
}

#[test]
fn the_next_check_is_one_interval_away() {
    assert_eq!(
        next_check_after(evening(19, 55, 0), 10),
        evening(19, 55, 10)
    );
}

#[test]
fn skipped_assets_are_summarized_instead_of_listed() {
    assert_eq!(skipped_not_listed_note(0), None);
    let note = skipped_not_listed_note(4_210).expect("some skipped");
    assert!(
        note.ends_with(
            "4210 skipped asset(s) not listed (already described or no longer in Immich)"
        ),
        "{note}"
    );
}

#[test]
fn skips_log_the_progress_line_at_most_every_interval_and_always_at_the_end() {
    use immich_analyze::progress::{Indicator, SKIP_PROGRESS_INTERVAL};

    let mut indicator = Indicator::new(4, "Processing completed");
    let start = indicator.start_time;

    assert!(
        indicator.inc_quiet("Skipped: a", start),
        "the first skip shows where the pass is"
    );
    assert!(
        !indicator.inc_quiet("Skipped: b", start + Duration::from_secs(1)),
        "then quiet"
    );
    assert!(
        indicator.inc_quiet("Skipped: c", start + SKIP_PROGRESS_INTERVAL),
        "again once the interval has passed"
    );
    assert_eq!(indicator.current, 3);
    assert!(
        indicator.current_message.is_empty(),
        "the line carries no skip message"
    );

    assert!(
        indicator.inc_quiet(
            "Skipped: d",
            start + SKIP_PROGRESS_INTERVAL + Duration::from_secs(1)
        ),
        "the last asset always logs, with the finish message"
    );
    assert_eq!(indicator.current, 4);
}

#[test]
fn a_logged_asset_resets_the_skip_interval() {
    use immich_analyze::progress::{Indicator, SKIP_PROGRESS_INTERVAL};

    let mut indicator = Indicator::new(10, "done");
    indicator.set_message_and_inc("Finished processing: a (took 40s)");
    let logged = indicator.last_display.expect("logged");
    assert!(
        !indicator.inc_quiet("Skipped: b", logged + Duration::from_secs(1)),
        "a skip right after a logged asset stays quiet"
    );
    assert!(indicator.inc_quiet("Skipped: c", logged + SKIP_PROGRESS_INTERVAL));
}

#[test]
fn large_monitor_bursts_throttle_skips_but_small_ones_list_them() {
    use immich_analyze::progress::MONITOR_LIST_EVERY_ASSET_UP_TO;

    let now = Instant::now();
    let wall = evening(12, 0, 0);
    let mut small = MonitorBurst::new(10);
    small.add(2);
    assert!(small.finish_one("Skipped: a", true, now, wall).is_none());
    assert_eq!(
        small.burst().map(|burst| burst.current_message.as_str()),
        Some("Skipped: a"),
        "a small burst shows each skip"
    );

    let mut large = MonitorBurst::new(10);
    large.add(MONITOR_LIST_EVERY_ASSET_UP_TO + 1);
    assert!(large.finish_one("Skipped: a", true, now, wall).is_none());
    assert!(
        large
            .finish_one("Skipped: b", true, now + Duration::from_secs(1), wall)
            .is_none()
    );
    let burst = large.burst().expect("counting");
    assert_eq!(burst.current, 2, "skips still count");
    assert!(
        burst.current_message.is_empty(),
        "but are not logged one by one"
    );
    assert!(
        large
            .finish_one("Finished processing: c (took 40s)", false, now, wall)
            .is_none()
    );
    assert_eq!(
        large.burst().map(|burst| burst.current_message.as_str()),
        Some("Finished processing: c (took 40s)"),
        "described assets are always logged"
    );
}
