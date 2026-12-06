//! Library-wide actions started from the status page.
//!
//! A *new pass* stops the current pass over the existing library (assets already started
//! finish) and starts another from the beginning; it needs combined mode, where the pass runs
//! in a loop. *Erasing the AI descriptions* removes every `[AI]...[/AI]` block from the
//! library, keeping human-written text, then starts a new pass. Processing waits while the
//! erase runs, and the erase starts once the assets being processed are done.

use crate::immich_api::ApiProvider;
use crate::utils::remove_ai_blocks;
use futures::stream::{self, StreamExt as _};
use log::{error, info};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::sync::Notify;

/// Descriptions updated at the same time while erasing.
const ERASE_CONCURRENCY: usize = 8;

static GENERATION: AtomicU64 = AtomicU64::new(0);
static NEW_PASS: Notify = Notify::const_new();
static RESTARTABLE: AtomicBool = AtomicBool::new(false);
static ERASING: AtomicBool = AtomicBool::new(false);
static API: OnceLock<Arc<ApiProvider>> = OnceLock::new();
static ERASE: Mutex<EraseProgress> = Mutex::new(EraseProgress {
    total: None,
    done: 0,
    failed: 0,
    finished_at: None,
    error: None,
});

/// Progress of the last erase.
#[derive(Clone, Debug, Serialize)]
pub struct EraseProgress {
    /// Descriptions with an AI block found (`None` while searching).
    pub total: Option<u64>,
    /// Descriptions updated.
    pub done: u64,
    /// Descriptions that could not be updated.
    pub failed: u64,
    /// When the erase ended (seconds since the Unix epoch).
    pub finished_at: Option<u64>,
    /// Why the erase stopped early, if it did.
    pub error: Option<String>,
}

/// State of the actions, for the status page.
#[derive(Clone, Debug, Serialize)]
pub struct State {
    /// Whether a new pass can be started (combined mode).
    pub restartable: bool,
    /// Whether an erase is running.
    pub erasing: bool,
    /// Progress of the running or last erase.
    pub erase: EraseProgress,
}

/// Gives the actions access to Immich, and says whether passes run in a loop (combined mode).
pub fn configure(api: Arc<ApiProvider>, restartable: bool) {
    if API.set(api).is_err() {
        log::warn!("Actions already configured");
    }
    RESTARTABLE.store(restartable, Ordering::Relaxed);
}

/// The Immich client, once configured.
#[must_use]
pub fn api() -> Option<Arc<ApiProvider>> {
    API.get().map(Arc::clone)
}

/// Number of the current pass; it changes when a new pass is requested.
#[must_use]
pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// Stops the current pass and starts a new one.
///
/// # Errors
/// Returns a message when passes do not run in a loop (not in combined mode).
pub fn request_new_pass() -> Result<(), String> {
    if !RESTARTABLE.load(Ordering::Relaxed) {
        return Err("A new pass needs combined mode (IMMICH_ANALYZE_MODE=combined)".to_owned());
    }
    GENERATION.fetch_add(1, Ordering::SeqCst);
    NEW_PASS.notify_waiters();
    info!("New pass over the library requested from the status page");
    Ok(())
}

/// Waits until a new pass is requested after pass `since`.
pub async fn wait_for_new_pass(since: u64) {
    loop {
        let notified = std::pin::pin!(NEW_PASS.notified());
        let mut notified = notified;
        notified.as_mut().enable();
        if generation() != since {
            return;
        }
        notified.await;
    }
}

/// Whether an erase is running (processing waits meanwhile).
#[must_use]
pub fn is_erasing() -> bool {
    ERASING.load(Ordering::SeqCst)
}

fn progress() -> std::sync::MutexGuard<'static, EraseProgress> {
    ERASE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The state shown on the status page.
#[must_use]
pub fn view() -> State {
    State {
        restartable: RESTARTABLE.load(Ordering::Relaxed),
        erasing: is_erasing(),
        erase: progress().clone(),
    }
}

/// Starts erasing every AI block of the library in the background, then a new pass.
///
/// # Errors
/// Returns a message when an erase is already running or Immich is not configured.
pub fn start_erase() -> Result<(), String> {
    let api = API
        .get()
        .map(Arc::clone)
        .ok_or_else(|| "Immich is not configured".to_owned())?;
    if ERASING.swap(true, Ordering::SeqCst) {
        return Err("An erase is already running".to_owned());
    }
    *progress() = EraseProgress {
        total: None,
        done: 0,
        failed: 0,
        finished_at: None,
        error: None,
    };
    info!("Erasing all AI descriptions, requested from the status page");
    tokio::spawn(async move {
        // Assets already being processed would write their description after the search:
        // wait for them (no new one starts during the erase).
        crate::settings::wait_until_idle().await;
        let result = erase(&api).await;
        {
            let mut state = progress();
            state.finished_at = Some(now_secs());
            if let Err(message) = &result {
                state.error = Some(message.clone());
            }
        }
        ERASING.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => {
                if let Err(message) = request_new_pass() {
                    info!("AI descriptions erased; {message}");
                }
            }
            Err(message) => error!("Erasing AI descriptions failed: {message}"),
        }
    });
    Ok(())
}

async fn erase(api: &ApiProvider) -> Result<(), String> {
    let found = api
        .find_by_description("[AI]")
        .await
        .map_err(|err| err.user_message())?;
    let with_blocks: Vec<_> = found
        .into_iter()
        .filter(|(_, description)| description.contains("[AI]"))
        .collect();
    progress().total = Some(u64::try_from(with_blocks.len()).unwrap_or(u64::MAX));
    info!("{} AI description(s) to erase", with_blocks.len());

    stream::iter(with_blocks)
        .for_each_concurrent(ERASE_CONCURRENCY, |(asset_id, description)| async move {
            let kept = remove_ai_blocks(&description);
            let result = api.update_description(&asset_id, &kept).await;
            match result {
                Ok(()) => {
                    let mut state = progress();
                    state.done = state.done.saturating_add(1);
                }
                Err(err) => {
                    log::warn!("Could not erase the AI description of {asset_id}: {err}");
                    let mut state = progress();
                    state.failed = state.failed.saturating_add(1);
                }
            }
        })
        .await;
    Ok(())
}
