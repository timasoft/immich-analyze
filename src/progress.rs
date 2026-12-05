use log::info;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How many recent completions the ETA is based on.
const RATE_WINDOW: usize = 50;

/// How often the monitor's progress line is logged at most while work keeps finishing.
pub const MONITOR_PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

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
pub struct Indicator {
    pub total: u64,
    pub current: u64,
    pub start_time: Instant,
    pub current_message: String,
    pub finish_message: String,
    /// Recent completions, for the ETA.
    pub rate: RateWindow,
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
        }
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
        if progress >= 100 {
            return format!("[{progress:3}%] {}/{} ({elapsed})", self.total, self.total);
        }
        let eta = self
            .rate
            .eta(self.total.saturating_sub(self.current), now)
            .map_or_else(|| "…".to_owned(), format_duration);
        format!(
            "[{progress:3}%] {}/{} ({elapsed}, ETA: {eta})",
            self.current, self.total
        )
    }

    pub fn display(&self) {
        let done = self.current >= self.total;
        info!("{}", self.status_line(Instant::now()));
        if done {
            info!("   {}", self.finish_message);
        } else if !self.current_message.is_empty() {
            info!("   {}", self.current_message);
        }
    }
}

/// How one monitor asset ended, for [`MonitorCounter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorOutcome {
    /// Described, skipped by the overwrite policy, or permanently rejected: nothing left to do.
    Finished,
    /// Failed; may be retried later.
    Failed,
}

/// Running totals for monitor mode, which has no fixed total to count down from.
///
/// Logged as `Monitor: 37 waiting, 12 finished, 1 failed (ETA: 25m 10s)` when an asset
/// finishes, at most every [`MONITOR_PROGRESS_INTERVAL`], and always when the queue empties.
#[derive(Debug, Default)]
pub struct MonitorCounter {
    finished: u64,
    failed: u64,
    rate: RateWindow,
    last_logged: Option<Instant>,
}

impl MonitorCounter {
    /// Assets with nothing left to do (described, skipped or permanently rejected).
    #[must_use]
    pub const fn finished(&self) -> u64 {
        self.finished
    }

    /// Failed attempts (an asset retried later counts once per failure).
    #[must_use]
    pub const fn failed(&self) -> u64 {
        self.failed
    }

    /// Records an outcome and returns the progress line if it is due to be logged.
    ///
    /// `waiting` is how many assets are still queued or in progress, `retries` how many are
    /// scheduled for another attempt.
    pub fn record(
        &mut self,
        outcome: MonitorOutcome,
        waiting: usize,
        retries: usize,
        now: Instant,
    ) -> Option<String> {
        match outcome {
            MonitorOutcome::Finished => self.finished = self.finished.saturating_add(1),
            MonitorOutcome::Failed => self.failed = self.failed.saturating_add(1),
        }
        self.rate.record(now);

        let due = waiting == 0
            || self.last_logged.is_none_or(|last| {
                now.saturating_duration_since(last) >= MONITOR_PROGRESS_INTERVAL
            });
        if !due {
            return None;
        }
        self.last_logged = Some(now);
        Some(self.line(waiting, retries, now))
    }

    /// The progress line for the current totals.
    #[must_use]
    pub fn line(&self, waiting: usize, retries: usize, now: Instant) -> String {
        let retry_part = if retries > 0 {
            format!(", {retries} to retry")
        } else {
            String::new()
        };
        let eta_part = if waiting > 0
            && let Some(eta) = self
                .rate
                .eta(u64::try_from(waiting).unwrap_or(u64::MAX), now)
        {
            format!(" (ETA: {})", format_duration(eta))
        } else {
            String::new()
        };
        format!(
            "Monitor: {waiting} waiting, {} finished, {} failed{retry_part}{eta_part}",
            self.finished, self.failed
        )
    }
}
