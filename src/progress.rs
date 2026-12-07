use chrono::{DateTime, Local, TimeDelta};
use log::{debug, info};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How many recent completions the ETA is based on.
const RATE_WINDOW: usize = 50;

/// How often the batch pass logs its progress line at most while it only skips assets.
///
/// A restart re-checks the whole library, and logging two lines per skipped asset (about
/// 1,800 lines a second) overflows the systemd journal's rate limit, which then drops the end
/// of the pass, results and statistics included.
pub const SKIP_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// Monitor bursts up to this many assets log every asset, skips included.
///
/// In larger bursts (a phone re-uploading thousands of photos that are already described),
/// skips are throttled like in the batch pass ([`Indicator::inc_quiet`]).
pub const MONITOR_LIST_EVERY_ASSET_UP_TO: u64 = 50;

/// How long the monitor stays silent while idle before logging that it is still watching.
pub const IDLE_HEARTBEAT_INTERVAL: Duration = Duration::from_hours(1);

/// Recent completion times, for an ETA that follows the current pace.
///
/// The ETA used to be `elapsed × remaining / done` since startup, which counts instant skips
/// (already described assets) and stalls alike, so it was far off for hours after either. The
/// window only looks at the last [`RATE_WINDOW`] completions.
#[derive(Debug, Clone, Default)]
pub struct RateWindow {
    finished: VecDeque<Instant>,
}

impl RateWindow {
    /// Records one completion at `now`.
    pub fn record(&mut self, now: Instant) {
        if self.finished.len() == RATE_WINDOW {
            self.finished.pop_front();
        }
        self.finished.push_back(now);
    }

    /// Average time per completion over the window, measured up to `now` so that a stall since
    /// the last completion makes the estimate longer instead of hiding it.
    ///
    /// `None` until two completions have been seen.
    #[must_use]
    pub fn per_item(&self, now: Instant) -> Option<Duration> {
        let first = *self.finished.front()?;
        let intervals = u32::try_from(self.finished.len().checked_sub(1)?).ok()?;
        if intervals == 0 {
            return None;
        }
        let last = *self.finished.back()?;
        let span = now.max(last).saturating_duration_since(first);
        span.checked_div(intervals)
    }

    /// Estimated time for `remaining` more completions at the current pace.
    #[must_use]
    pub fn eta(&self, remaining: u64, now: Instant) -> Option<Duration> {
        let per_item = self.per_item(now)?;
        Some(per_item.saturating_mul(u32::try_from(remaining).unwrap_or(u32::MAX)))
    }
}

/// Formats a duration for log lines: `42s`, `29m 02s`, `4h 05m`, `2d 03h`.
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (days, hours, minutes, seconds) = (
        secs / 86_400,
        secs % 86_400 / 3_600,
        secs % 3_600 / 60,
        secs % 60,
    );
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Simple textual progress display without external dependencies
#[derive(Debug)]
pub struct Indicator {
    pub total: u64,
    pub current: u64,
    pub start_time: Instant,
    pub current_message: String,
    pub finish_message: String,
    /// Recent completions, for the ETA.
    pub rate: RateWindow,
    /// Prefix for the status line (`Monitor`), empty for the batch pass.
    pub label: String,
    /// When the status line was last logged, for [`Self::inc_quiet`].
    pub last_display: Option<Instant>,
}

impl Indicator {
    #[must_use]
    pub fn new(total: u64, finish_message: &str) -> Self {
        Self {
            total,
            current: 0,
            start_time: Instant::now(),
            current_message: String::new(),
            finish_message: finish_message.to_owned(),
            rate: RateWindow::default(),
            label: String::new(),
            last_display: None,
        }
    }

    /// Prefixes the status line with `label`, e.g. `Monitor [ 40%] 2/5 (…)`.
    #[must_use]
    pub fn with_label(mut self, label: &str) -> Self {
        label.clone_into(&mut self.label);
        self
    }

    /// Raises the total by `count`, for work that arrives while counting (new monitor uploads).
    pub const fn add_total(&mut self, count: u64) {
        self.total = self.total.saturating_add(count);
    }
    pub fn set_message(&mut self, message: &str) {
        message.clone_into(&mut self.current_message);
        self.display();
    }
    pub fn inc(&mut self) {
        self.current = self.current.saturating_add(1);
        self.rate.record(Instant::now());
        self.display();
    }
    pub fn set_message_and_inc(&mut self, message: &str) {
        message.clone_into(&mut self.current_message);
        self.inc();
    }

    /// Counts one skipped asset without a line of its own: `message` is logged at debug level,
    /// and the status line only when [`SKIP_PROGRESS_INTERVAL`] has passed since the last one,
    /// or when this was the last asset (which also logs the finish message).
    ///
    /// Returns whether the status line was logged.
    pub fn inc_quiet(&mut self, message: &str, now: Instant) -> bool {
        self.current = self.current.saturating_add(1);
        self.rate.record(now);
        debug!("   {message}");
        let due = self.current >= self.total
            || self
                .last_display
                .is_none_or(|last| now.saturating_duration_since(last) >= SKIP_PROGRESS_INTERVAL);
        if due {
            self.current_message.clear();
            self.display_at(now);
        }
        due
    }

    /// The `[ 42%] 123/456 (elapsed, ETA: …)` part of the progress line.
    #[must_use]
    pub fn status_line(&self, now: Instant) -> String {
        let progress: u8 = self
            .current
            .saturating_mul(100)
            .checked_div(self.total)
            .unwrap_or(0)
            .min(100)
            .try_into()
            .unwrap_or(100);
        let elapsed = format_duration(now.saturating_duration_since(self.start_time));
        let prefix = if self.label.is_empty() {
            String::new()
        } else {
            format!("{} ", self.label)
        };
        if progress >= 100 {
            return format!(
                "{prefix}[{progress:3}%] {}/{} ({elapsed})",
                self.total, self.total
            );
        }
        let eta = self
            .rate
            .eta(self.total.saturating_sub(self.current), now)
            .map_or_else(|| "…".to_owned(), format_duration);
        format!(
            "{prefix}[{progress:3}%] {}/{} ({elapsed}, ETA: {eta})",
            self.current, self.total
        )
    }

    pub fn display(&mut self) {
        self.display_at(Instant::now());
    }

    /// Logs the status line as of `now`, then the finish message or the current message.
    fn display_at(&mut self, now: Instant) {
        self.last_display = Some(now);
        let done = self.current >= self.total;
        info!("{}", self.status_line(now));
        if done {
            info!("   {}", self.finish_message);
        } else if !self.current_message.is_empty() {
            info!("   {}", self.current_message);
        }
    }
}

/// Batch-style progress for monitor mode, counted per burst of uploads.
///
/// A burst starts when the monitor queues assets while idle and ends when the last of them
/// finishes. Uploads (and retries) that arrive during a burst raise its total, so the line reads
/// `Monitor [ 40%] 2/5 (1m 20s, ETA: 2m 00s)` like the batch pass. Once the burst ends, the
/// monitor says it is waiting and when it checks next, and while idle it repeats that every
/// [`IDLE_HEARTBEAT_INTERVAL`] so a quiet container does not look stuck.
#[derive(Debug)]
pub struct MonitorBurst {
    /// The burst being counted, `None` while idle.
    burst: Option<Indicator>,
    /// Seconds between Immich polls, for the waiting line.
    poll_interval_secs: u32,
    /// When the monitor polls Immich next, if known.
    next_check: Option<DateTime<Local>>,
    /// When the last burst ended (or idling started), for the heartbeat.
    idle_since: Option<Instant>,
    /// When the last idle line was logged.
    last_idle_line: Option<Instant>,
    /// When the next idle line is due (the first poll an hour after the last one), shown in
    /// the idle lines so a quiet log between them does not look stuck.
    next_log_update: Option<DateTime<Local>>,
}

impl MonitorBurst {
    /// Label in front of the monitor's status line.
    pub const LABEL: &str = "Monitor";

    #[must_use]
    pub const fn new(poll_interval_secs: u32) -> Self {
        Self {
            burst: None,
            poll_interval_secs,
            next_check: None,
            idle_since: None,
            last_idle_line: None,
            next_log_update: None,
        }
    }

    /// Adds `count` queued assets to the current burst, starting one if idle.
    pub fn add(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        if let Some(burst) = &mut self.burst {
            burst.add_total(count);
        } else {
            self.burst = Some(
                Indicator::new(count, &rust_i18n::t!("monitor.burst_complete"))
                    .with_label(Self::LABEL),
            );
            self.idle_since = None;
            self.last_idle_line = None;
            self.next_log_update = None;
        }
    }

    /// The current burst, `None` while idle.
    #[must_use]
    pub const fn burst(&self) -> Option<&Indicator> {
        self.burst.as_ref()
    }

    /// Records when the monitor polls Immich next.
    pub const fn set_next_check(&mut self, next_check: DateTime<Local>) {
        self.next_check = Some(next_check);
    }

    /// Logs the status line with `message` for an asset that is being analyzed.
    pub fn set_message(&mut self, message: &str) {
        if let Some(burst) = &mut self.burst {
            burst.set_message(message);
        }
    }

    /// Counts one finished asset (described, skipped, blocked or failed) and logs the status
    /// line with `message`. `now` and `wall` are the same moment on the monotonic and the
    /// local clock. A `skipped` asset in a burst larger than
    /// [`MONITOR_LIST_EVERY_ASSET_UP_TO`] only updates the throttled progress line.
    ///
    /// Returns the waiting line to log when this was the last asset of the burst.
    pub fn finish_one(
        &mut self,
        message: &str,
        skipped: bool,
        now: Instant,
        wall: DateTime<Local>,
    ) -> Option<String> {
        let burst = self.burst.as_mut()?;
        if skipped && burst.total > MONITOR_LIST_EVERY_ASSET_UP_TO {
            burst.inc_quiet(message, now);
        } else {
            burst.set_message_and_inc(message);
        }
        if burst.current < burst.total {
            return None;
        }
        self.burst = None;
        self.idle_since = Some(now);
        self.idle_line_logged(now, wall);
        Some(self.waiting_line())
    }

    /// Records that an idle line goes out at `now` / `wall`, and when the next one is due.
    fn idle_line_logged(&mut self, now: Instant, wall: DateTime<Local>) {
        self.last_idle_line = Some(now);
        self.next_log_update = self
            .next_check
            .map(|next_check| next_idle_line_at(wall, next_check, self.poll_interval_secs));
    }

    /// `Monitor: all caught up, waiting for new uploads (checking every 10s, next check at
    /// 19:55:10; next log update at 20:55:10)`.
    #[must_use]
    pub fn waiting_line(&self) -> String {
        format!(
            "{}: all caught up, waiting for new uploads ({})",
            Self::LABEL,
            self.schedule()
        )
    }

    /// Returns the idle heartbeat line when one is due at `now` (`wall` on the local clock):
    /// the monitor has had no work for [`IDLE_HEARTBEAT_INTERVAL`] since the last idle line.
    pub fn idle_heartbeat(&mut self, now: Instant, wall: DateTime<Local>) -> Option<String> {
        if self.burst.is_some() {
            return None;
        }
        let Some(idle_since) = self.idle_since else {
            // Idle from startup: count from the first check.
            self.idle_since = Some(now);
            self.last_idle_line = Some(now);
            return None;
        };
        let last = self.last_idle_line.unwrap_or(idle_since);
        if now.saturating_duration_since(last) < IDLE_HEARTBEAT_INTERVAL {
            return None;
        }
        self.idle_line_logged(now, wall);
        Some(format!(
            "{}: idle, no new uploads for {}; still watching ({})",
            Self::LABEL,
            format_duration(now.saturating_duration_since(idle_since)),
            self.schedule()
        ))
    }

    /// `checking every 10s, next check at 19:55:10; next log update at 20:55:10`.
    fn schedule(&self) -> String {
        let every = format_duration(Duration::from_secs(u64::from(self.poll_interval_secs)));
        let next_check = self
            .next_check
            .map(|next| format!(", next check at {}", next.format("%H:%M:%S")))
            .unwrap_or_default();
        let next_log_update = self
            .next_log_update
            .map(|update| format!("; next log update at {}", update.format("%H:%M:%S")))
            .unwrap_or_default();
        format!("checking every {every}{next_check}{next_log_update}")
    }
}

/// When the next idle line is logged, for one logged at `wall`.
///
/// The idle check runs after each poll, so the line goes out at the first poll at least
/// [`IDLE_HEARTBEAT_INTERVAL`] after `wall`. Polls run at `next_check` and every
/// `poll_interval_secs` after it; with a 10-minute interval that is up to 10 minutes past the
/// hour.
#[must_use]
pub fn next_idle_line_at(
    wall: DateTime<Local>,
    next_check: DateTime<Local>,
    poll_interval_secs: u32,
) -> DateTime<Local> {
    let interval = i64::from(poll_interval_secs.max(1));
    let heartbeat = i64::try_from(IDLE_HEARTBEAT_INTERVAL.as_secs()).unwrap_or(i64::MAX);
    let due = wall
        .checked_add_signed(TimeDelta::seconds(heartbeat))
        .unwrap_or(wall);
    let wait = due.signed_duration_since(next_check).num_seconds().max(0);
    // Whole intervals after `next_check`, rounded up so the poll is not before `due`.
    let polls = wait
        .saturating_add(interval.saturating_sub(1))
        .checked_div(interval)
        .unwrap_or(0);
    next_check
        .checked_add_signed(TimeDelta::seconds(polls.saturating_mul(interval)))
        .unwrap_or(next_check)
}

/// When a poll starting now is followed by the next one, `poll_interval_secs` later.
#[must_use]
pub fn next_check_after(now: DateTime<Local>, poll_interval_secs: u32) -> DateTime<Local> {
    now.checked_add_signed(TimeDelta::seconds(i64::from(poll_interval_secs)))
        .unwrap_or(now)
}
