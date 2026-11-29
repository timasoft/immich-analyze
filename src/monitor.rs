use crate::{
    config::{MonitorConfig, ProcessingContext},
    error::AnalysisError,
    health::mark_activity,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::ApiProvider,
    prompt_enricher::enrich_prompt_if_needed,
    utils::{
        OverwriteDecision, blocked_marker_text, build_final_description, check_overwrite_policy,
    },
};
use bytes::Bytes;
use log::{error, info, warn};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{Semaphore, mpsc as tokio_mpsc},
    time::{Instant, MissedTickBehavior},
};
use uuid::Uuid;

/// Process a downloaded thumbnail and write the AI description back to the asset.
///
/// # Errors
/// Returns [`AnalysisError::PermanentlyRejected`] when the provider permanently refused the image,
/// and propagates any failure of the overwrite-policy check, the analysis, or the description update.
pub async fn process_new_asset(
    ctx: &ProcessingContext<'_>,
    image_data: Bytes,
    asset_id: Uuid,
) -> Result<(), AnalysisError> {
    info!(
        "{}",
        rust_i18n::t!("monitor.asset_detected", asset_id = asset_id)
    );

    let existing_description = match check_overwrite_policy(
        ctx.immich_api_provider,
        &asset_id,
        ctx.overwrite_policy,
    )
    .await
    {
        Ok(OverwriteDecision::Skip) => {
            info!(
                "{}",
                rust_i18n::t!("monitor.asset_already_described", asset_id = asset_id)
            );
            return Ok(());
        }
        Ok(OverwriteDecision::SkipBlocked { reason }) => {
            warn!(
                "{}",
                rust_i18n::t!(
                    "error.permanently_rejected",
                    asset_id = asset_id,
                    reason = reason
                )
            );
            return Ok(());
        }
        Ok(OverwriteDecision::AnalyzeFresh) => None,
        Ok(OverwriteDecision::PreserveExisting(desc)) => Some(desc),
        Err(err) => return Err(err),
    };

    let final_prompt = enrich_prompt_if_needed(ctx, &asset_id)
        .await
        .unwrap_or_else(|| ctx.prompt.to_owned());

    let (analysis, rejected) = match ctx
        .host_manager
        .analyze_image(image_data, &final_prompt, asset_id)
        .await
    {
        Ok(analysis) => (analysis, false),
        Err(AnalysisError::ProviderRejected {
            status, message, ..
        }) => (
            ImageAnalysisResult {
                asset_id,
                description: blocked_marker_text(status, &message),
            },
            true,
        ),
        // Logged once by the caller, together with the retry decision.
        Err(err) => return Err(err),
    };

    if !rejected {
        info!(
            "{}",
            rust_i18n::t!("monitor.processing_success", asset_id = asset_id)
        );
    }

    let final_description = build_final_description(
        &analysis,
        ctx.immich_api_provider,
        ctx.preserve_human,
        existing_description,
        ctx.disable_ai_wrapper,
    )
    .await?;

    ctx.immich_api_provider
        .update_description(&analysis.asset_id, &final_description)
        .await?;

    if rejected {
        warn!(
            "{}",
            rust_i18n::t!(
                "error.permanently_rejected",
                asset_id = asset_id,
                reason = analysis.description
            )
        );
    } else {
        info!(
            "{}",
            rust_i18n::t!("monitor.description_updated", asset_id = asset_id)
        );
    }

    if rejected {
        Err(AnalysisError::PermanentlyRejected {
            asset_id,
            reason: analysis.description,
        })
    } else {
        Ok(())
    }
}

/// Upper bound for the retry backoff.
const MAX_RETRY_DELAY: Duration = Duration::from_hours(1);

/// How long monitor mode keeps re-listing a window while some API key's listing fails, before
/// moving on anyway (so a permanently broken key cannot make every poll list the whole library).
const MAX_LISTING_LAG: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// Monitor for new assets by polling the Immich API until a stop signal arrives.
///
/// Assets that fail with a retryable error ([`AnalysisError::is_retryable`]) are retried with
/// exponential backoff (poll interval × 2ⁿ, capped at one hour), up to
/// [`MonitorConfig::monitor_retry_attempts`] times.
///
/// # Panics
/// Panics if the SIGTERM or SIGINT handler cannot be installed.
pub async fn run(
    immich_api_provider: Arc<ApiProvider>,
    prompt: &str,
    config: &MonitorConfig,
    host_manager: Arc<HostManager>,
) {
    rust_i18n::set_locale(&config.lang);

    let (stop_tx, mut stop_rx) = tokio_mpsc::channel(1);
    // Handle CTRL-C signal
    tokio::spawn({
        let lang_clone = config.lang.clone();
        async move {
            rust_i18n::set_locale(&lang_clone);
            let mut sigterm =
                signal(SignalKind::terminate()).expect("Failed to set up SIGTERM handler");
            let mut sigint =
                signal(SignalKind::interrupt()).expect("Failed to set up SIGINT handler");
            tokio::select! {
                _ = sigterm.recv() => {
                    info!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGTERM"));
                }
                _ = sigint.recv() => {
                    info!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGINT"));
                }
            }
            let _: Result<(), tokio_mpsc::error::SendError<()>> = stop_tx.send(()).await;
        }
    });

    let bg_ctx = BackgroundCtx {
        immich_api_provider,
        prompt: prompt.to_owned(),
        host_manager,
        processing_assets: Arc::default(),
        retries: Arc::default(),
        slots: Arc::new(Semaphore::new(config.max_concurrent)),
    };

    info!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
    info!("{}", rust_i18n::t!("monitor.stop_instructions"));

    let mut known_assets: HashSet<Uuid> = HashSet::new();
    let mut poll_interval =
        tokio::time::interval(Duration::from_secs(u64::from(config.api_poll_interval)));
    poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut is_first_poll = true;
    let mut last_poll_time: Option<chrono::DateTime<chrono::Utc>> = None;

    loop {
        tokio::select! {
            Some(()) = stop_rx.recv() => {
                info!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
                return;
            }
            _ = poll_interval.tick() => {
                mark_activity();
                handle_api_poll(
                    &mut known_assets,
                    &mut is_first_poll,
                    &mut last_poll_time,
                    config,
                    &bg_ctx,
                )
                .await;
                spawn_due_retries(config, &bg_ctx);
            }
        }
    }
}

/// Retry bookkeeping for one asset.
#[derive(Debug, Clone, Copy)]
struct RetryState {
    /// Failures so far (the first attempt included).
    failures: u32,
    /// Earliest time the next attempt may start.
    due: Instant,
}

#[derive(Clone)]
struct BackgroundCtx {
    immich_api_provider: Arc<ApiProvider>,
    prompt: String,
    host_manager: Arc<HostManager>,
    /// Assets with a processing task in flight.
    processing_assets: Arc<Mutex<HashSet<Uuid>>>,
    /// Assets waiting for another attempt after a transient failure.
    retries: Arc<Mutex<HashMap<Uuid, RetryState>>>,
    /// Caps how many assets are downloaded and analyzed at once (`--max-concurrent`).
    /// Without it every new asset and due retry would hit the AI service simultaneously.
    slots: Arc<Semaphore>,
}

/// Locks a bookkeeping set; a poisoned lock is recovered because the data stays consistent
/// (every critical section is a single insert/remove).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Backoff before retry number `failures`: poll interval × 2^(failures - 1), capped.
fn retry_delay(poll_interval_secs: u32, failures: u32) -> Duration {
    let factor = 2_u64.saturating_pow(failures.saturating_sub(1));
    Duration::from_secs(u64::from(poll_interval_secs).max(1).saturating_mul(factor))
        .min(MAX_RETRY_DELAY)
}

async fn handle_api_poll(
    known_assets: &mut HashSet<Uuid>,
    is_first_poll: &mut bool,
    last_poll_time: &mut Option<chrono::DateTime<chrono::Utc>>,
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
) {
    let poll_started = chrono::Utc::now();
    // The first poll only sets the watermark. Listing the whole library here would duplicate
    // the batch pass in combined mode, and every later poll filters by `createdAfter` anyway,
    // so pre-existing assets can never show up as "new". Later polls look back two intervals,
    // so uploads from just before startup are still picked up.
    if *is_first_poll {
        *is_first_poll = false;
        *last_poll_time = Some(poll_started);
        info!(
            "Watching for assets uploaded after {}",
            poll_started
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
        );
        return;
    }

    #[expect(clippy::arithmetic_side_effects)]
    let buffer_secs = i64::from(config.api_poll_interval) * 2;
    let since_time = last_poll_time
        .unwrap_or(poll_started)
        .checked_sub_signed(chrono::Duration::seconds(buffer_secs))
        .unwrap_or(poll_started);
    let since_iso = since_time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let listing_result = bg_ctx
        .immich_api_provider
        .list_assets(Some(&since_iso))
        .await;

    let listing = match listing_result {
        Ok(listing) => listing,
        Err(err) => {
            error!("API polling failed: {}", err.user_message());
            return;
        }
    };

    for asset in listing.assets {
        if known_assets.contains(&asset.id) {
            continue;
        }
        if spawn_processing(config, bg_ctx, asset.id) {
            known_assets.insert(asset.id);
            info!(
                "{}",
                rust_i18n::t!("monitor.api_asset_queued", asset_id = asset.id.to_string())
            );
        }
    }

    // Keep the window open while a key's listing fails, so its new assets are picked up once it
    // recovers — but not forever.
    let keep_window = listing.failed_keys > 0
        && last_poll_time
            .is_some_and(|last| poll_started.signed_duration_since(last) < MAX_LISTING_LAG);
    if keep_window {
        warn!(
            "{} API key(s) failed to list assets; re-checking the same time window on the next poll",
            listing.failed_keys
        );
    } else {
        *last_poll_time = Some(poll_started);
    }
}

/// Starts processing tasks for every retry that is due.
fn spawn_due_retries(config: &MonitorConfig, bg_ctx: &BackgroundCtx) {
    let now = Instant::now();
    let due: Vec<(Uuid, u32)> = lock(&bg_ctx.retries)
        .iter()
        .filter(|(_, state)| state.due <= now)
        .map(|(asset_id, state)| (*asset_id, state.failures))
        .collect();
    for (asset_id, failures) in due {
        if spawn_processing(config, bg_ctx, asset_id) {
            info!(
                "{}",
                rust_i18n::t!(
                    "monitor.retry_started",
                    asset_id = asset_id,
                    attempt = failures,
                    max = config.monitor_retry_attempts
                )
            );
        }
    }
}

/// Spawns a background task that processes `asset_id`.
///
/// The task waits for a free slot in [`BackgroundCtx::slots`] before downloading the thumbnail,
/// so at most `max_concurrent` assets are in flight; the rest queue cheaply (no image held).
///
/// Returns `false` (and does nothing) if the asset is already being processed or queued.
fn spawn_processing(config: &MonitorConfig, bg_ctx: &BackgroundCtx, asset_id: Uuid) -> bool {
    if !lock(&bg_ctx.processing_assets).insert(asset_id) {
        return false;
    }

    let task_ctx = bg_ctx.clone();
    let task_config = config.clone();
    tokio::spawn(async move {
        rust_i18n::set_locale(&task_config.lang);
        // The semaphore is never closed, so acquiring only fails if that invariant breaks.
        let Ok(_permit) = Arc::clone(&task_ctx.slots).acquire_owned().await else {
            lock(&task_ctx.processing_assets).remove(&asset_id);
            return;
        };
        let result = process_monitored_asset(&task_config, &task_ctx, asset_id).await;
        lock(&task_ctx.processing_assets).remove(&asset_id);
        record_outcome(&task_config, &task_ctx, asset_id, result);
    });
    true
}

/// Downloads the thumbnail and runs [`process_new_asset`].
async fn process_monitored_asset(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
) -> Result<(), AnalysisError> {
    let thumbnail_data = bg_ctx
        .immich_api_provider
        .get_thumbnail_bytes(&asset_id, config.thumbnail_size)
        .await?;

    let ctx = ProcessingContext::new(
        &bg_ctx.immich_api_provider,
        &bg_ctx.prompt,
        &bg_ctx.host_manager,
        config.overwrite_policy,
        config.enrich_prompt,
        config.preserve_human,
        config.disable_ai_wrapper,
    );

    process_new_asset(&ctx, thumbnail_data, asset_id).await
}

/// Logs the result of a processing task and schedules a retry for transient failures.
fn record_outcome(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
    result: Result<(), AnalysisError>,
) {
    let mut retries = lock(&bg_ctx.retries);
    let err = match result {
        Ok(()) => {
            retries.remove(&asset_id);
            return;
        }
        Err(err) => err,
    };

    if !err.is_retryable() || config.monitor_retry_attempts == 0 {
        retries.remove(&asset_id);
        drop(retries);
        if !err.is_silent_background_error() {
            error!(
                "Background processing error for: {asset_id}: {}",
                err.user_message()
            );
        }
        return;
    }

    let max = config.monitor_retry_attempts;
    let failures = retries
        .get(&asset_id)
        .map_or(0, |state| state.failures)
        .saturating_add(1);

    if failures > max {
        retries.remove(&asset_id);
        drop(retries);
        error!(
            "{}",
            rust_i18n::t!(
                "monitor.retry_giving_up",
                asset_id = asset_id,
                attempts = failures,
                error = err.user_message()
            )
        );
        return;
    }

    let delay = retry_delay(config.api_poll_interval, failures);
    retries.insert(
        asset_id,
        RetryState {
            failures,
            due: Instant::now()
                .checked_add(delay)
                .unwrap_or_else(Instant::now),
        },
    );
    drop(retries);
    warn!(
        "{}",
        rust_i18n::t!(
            "monitor.retry_scheduled",
            asset_id = asset_id,
            attempt = failures,
            max = max,
            delay = delay.as_secs(),
            error = err.user_message()
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{OverwritePolicy, ThumbnailSize};
    use std::num::NonZeroU32;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path_regex},
    };

    fn monitor_config(max_concurrent: usize) -> MonitorConfig {
        MonitorConfig {
            lang: "en".to_owned(),
            overwrite_policy: OverwritePolicy::All,
            api_poll_interval: 10,
            monitor_retry_attempts: 0,
            enrich_prompt: false,
            preserve_human: false,
            disable_ai_wrapper: false,
            thumbnail_size: ThumbnailSize::Thumbnail,
            max_concurrent,
        }
    }

    /// The first poll only records the start time: no full-library listing (combined mode's
    /// batch pass already does that), and nothing is processed.
    #[tokio::test]
    async fn first_poll_sets_the_watermark_without_listing_the_library() {
        let immich = MockServer::start().await;
        let config = monitor_config(1);
        let bg_ctx = BackgroundCtx {
            immich_api_provider: Arc::new(
                ApiProvider::new(&immich.uri(), &["key".to_owned()]).expect("valid provider"),
            ),
            prompt: "describe".to_owned(),
            host_manager: Arc::new(HostManager::new(
                vec!["http://127.0.0.1:9".to_owned()],
                crate::args::Interface::Ollama,
                reqwest::Client::new(),
                "test-model".to_owned(),
                1,
                NonZeroU32::new(1),
                Duration::from_millis(1),
                Duration::from_mins(1),
                None,
                0,
            )),
            processing_assets: Arc::default(),
            retries: Arc::default(),
            slots: Arc::new(Semaphore::new(1)),
        };

        let mut known_assets = HashSet::new();
        let mut is_first_poll = true;
        let mut last_poll_time = None;
        handle_api_poll(
            &mut known_assets,
            &mut is_first_poll,
            &mut last_poll_time,
            &config,
            &bg_ctx,
        )
        .await;

        assert!(!is_first_poll);
        assert!(last_poll_time.is_some(), "watermark recorded");
        assert!(known_assets.is_empty());
        let requests = immich
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(requests.is_empty(), "no Immich listing on the first poll");
    }

    /// Monitor mode must start at most `max_concurrent` assets at once, however many are queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn monitor_mode_caps_in_flight_assets_at_max_concurrent() {
        let immich = MockServer::start().await;
        // Slow thumbnail downloads keep every started task "in flight" while we count.
        Mock::given(method("GET"))
            .and(path_regex("^/api/assets/[^/]+/thumbnail$"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(800)))
            .mount(&immich)
            .await;

        let config = monitor_config(2);
        let bg_ctx = BackgroundCtx {
            immich_api_provider: Arc::new(
                ApiProvider::new(&immich.uri(), &["key".to_owned()]).expect("valid provider"),
            ),
            prompt: "describe".to_owned(),
            host_manager: Arc::new(HostManager::new(
                vec!["http://127.0.0.1:9".to_owned()],
                crate::args::Interface::Ollama,
                reqwest::Client::new(),
                "test-model".to_owned(),
                1,
                NonZeroU32::new(1),
                Duration::from_millis(1),
                Duration::from_mins(1),
                None,
                0,
            )),
            processing_assets: Arc::default(),
            retries: Arc::default(),
            slots: Arc::new(Semaphore::new(config.max_concurrent)),
        };

        for id in 1..=6_u128 {
            assert!(spawn_processing(&config, &bg_ctx, Uuid::from_u128(id)));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = immich
            .received_requests()
            .await
            .expect("request recording enabled")
            .len();
        assert_eq!(
            started, 2,
            "only max_concurrent downloads may start at once"
        );
        assert_eq!(
            lock(&bg_ctx.processing_assets).len(),
            6,
            "the rest stay queued"
        );
    }
}
