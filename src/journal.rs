//! Keeps the latest log lines in memory for the status page, while logging to the console as
//! before (`RUST_LOG` still applies).

use log::{Log, Metadata, Record};
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// Number of log lines kept.
pub const CAPACITY: usize = 500;

static LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

struct Tee {
    console: env_logger::Logger,
}

impl Log for Tee {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.console.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.console.matches(record) {
            return;
        }
        self.console.log(record);
        let line = format!(
            "{} {:<5} {}: {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            record.level(),
            record.target(),
            record.args()
        );
        let mut lines = LINES.lock().unwrap_or_else(PoisonError::into_inner);
        if lines.len() >= CAPACITY {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn flush(&self) {
        self.console.flush();
    }
}

/// Installs the logger: the console logger configured by `RUST_LOG`, plus the in-memory copy.
pub fn init() {
    let console = env_logger::Builder::from_default_env().build();
    let max_level = console.filter();
    if log::set_boxed_logger(Box::new(Tee { console })).is_ok() {
        log::set_max_level(max_level);
    }
}

/// The latest log lines, oldest first.
#[must_use]
pub fn lines() -> Vec<String> {
    LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}
