use crate::{
    args::ThumbnailSize,
    asset_processing::{is_skip, outcome_message},
    config::{MonitorConfig, ProcessingContext},
    error::AnalysisError,
    health::mark_activity,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, PendingAsset},
    progress::{MonitorBurst, next_check_after},
    prompt_enricher::enrich_prompt_if_needed,
    slots::{Lane, Slots},
    utils::{
        OverwriteDecision, blocked_marker_text, build_final_description, check_overwrite_policy,
    },
};
use chrono::{DateTime, TimeDelta, Utc};
use log::{debug, error, info, warn};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

/// Checks the overwrite policy, then downloads the thumbnail and writes the AI description back
/// to the asset.
///
/// The thumbnail is only downloaded once the policy says the asset will be analyzed, so skipped
/// assets cost a single metadata request (same order as batch mode). Once it is downloaded, the
/// `Processing: …` line is logged through `progress`; the caller logs how the asset ended.
///
/// # Errors
/// Like batch mode, a skipped asset ends in an error that is not a failure:
/// [`AnalysisError::AlreadyProcessed`] when the overwrite policy keeps its description, and
/// [`AnalysisError::PermanentlyRejected`] when it was blocked before or the provider permanently
/// refused the image now. Any failure of the overwrite-policy check, the thumbnail download,
/// the analysis, or the description update is propagated.
pub async fn process_new_asset(
    ctx: &ProcessingContext<'_>,
    asset_id: Uuid,
    thumbnail_size: ThumbnailSize,
    progress: &Mutex<MonitorBurst>,
) -> Result<(), AnalysisError> {
    let label = ctx.immich_api_provider.asset_label(&asset_id);

    let existing_description =
        match check_overwrite_policy(ctx.immich_api_provider, &asset_id, ctx.overwrite_policy)
            .await?
        {
            OverwriteDecision::Skip => return Err(AnalysisError::AlreadyProcessed { asset_id }),
            OverwriteDecision::SkipBlocked { reason } => {
                return Err(AnalysisError::PermanentlyRejected { asset_id, reason });
            }
            OverwriteDecision::AnalyzeFresh => None,
            OverwriteDecision::PreserveExisting(desc) => Some(desc),
        };

    let image_data = ctx
        .immich_api_provider
        .get_thumbnail_bytes(&asset_id, thumbnail_size)
        .await?;
    lock(progress).set_message(&rust_i18n::t!("progress.processing", asset_id = label));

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

    let final_description = build_final_description(
        &analysis,
        ctx.immich_api_provider,
        ctx.keeps_human_text(),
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
                asset_id = label,
                reason = analysis.description
            )
        );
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
const MAX_LISTING_LAG: TimeDelta = TimeDelta::hours(1);

/// How long monitor mode waits for Immich to generate the thumbnail of a new upload.
///
/// Long enough for a large backup to work through Immich's thumbnail queue;
/// an asset whose thumbnail job failed is not waited for forever.
pub const MAX_PENDING_THUMBNAIL_WAIT: TimeDelta = TimeDelta::hours(6);

/// Where monitoring starts. [`StartState::default`] starts fresh: watch uploads from the
/// first poll on, with a concurrency limit of its own.
#[derive(Debug, Default)]
pub struct StartState {
    /// Assets handled elsewhere (combined mode's batch pass); the monitor never queues them.
    pub known_assets: HashSet<Uuid>,
    /// Upload time to watch from. `None` sets it on the first poll.
    pub watermark: Option<DateTime<Utc>>,
    /// Assets that had no thumbnail yet when the batch listing ran; the monitor picks them up
    /// once Immich generates it (if uploaded within [`MAX_PENDING_THUMBNAIL_WAIT`]).
    pub pending: Vec<PendingAsset>,
    /// Concurrency limit shared with the batch pass. `None` creates one with
    /// [`MonitorConfig::max_concurrent`] slots.
    pub slots: Option<Arc<Slots>>,
}

/// Monitor for new assets by polling the Immich API. Runs until the task is dropped (the
/// binary stops it on SIGTERM/SIGINT).
///
/// Assets that fail with a retryable error ([`AnalysisError::is_retryable`]) are retried with
/// exponential backoff (poll interval × 2ⁿ, capped at one hour), up to
/// [`MonitorConfig::monitor_retry_attempts`] times.
///
/// New uploads that Immich has not generated a thumbnail for yet are remembered and picked up
/// once it exists, see [`MAX_PENDING_THUMBNAIL_WAIT`].
pub async fn run(
    immich_api_provider: Arc<ApiProvider>,
    prompt: &str,
    config: &MonitorConfig,
    host_manager: Arc<HostManager>,
    start: StartState,
) {
    let bg_ctx = BackgroundCtx {
        immich_api_provider,
        prompt: prompt.to_owned(),
        host_manager,
        processing_assets: Arc::default(),
        retries: Arc::default(),
        slots: start
            .slots
            .unwrap_or_else(|| Slots::new(config.max_concurrent)),
        progress: Arc::new(Mutex::new(MonitorBurst::new(config.api_poll_interval))),
    };

    info!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
    info!("{}", rust_i18n::t!("monitor.stop_instructions"));

    let mut state = PollState::new(start.known_assets, start.watermark);
    state.seed_pending(&start.pending, Utc::now());
    let mut poll_interval =
        tokio::time::interval(Duration::from_secs(u64::from(config.api_poll_interval)));
    poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        // The idle heartbeat is timed from when each poll was scheduled, not from when it
        // finished: a poll that ran a little faster than the one an hour earlier would
        // otherwise push the hourly line one whole poll interval late.
        let tick = poll_interval.tick().await.into_std();
        let tick_wall = chrono::Local::now();
        mark_activity();
        lock(&bg_ctx.progress)
            .set_next_check(next_check_after(tick_wall, config.api_poll_interval));
        handle_api_poll(&mut state, config, &bg_ctx).await;
        spawn_due_retries(config, &bg_ctx);
        let heartbeat = lock(&bg_ctx.progress).idle_heartbeat(tick, tick_wall);
        if let Some(line) = heartbeat {
            info!("{line}");
        }
    }
}

/// An upload still waiting for its thumbnail.
#[derive(Debug, Clone, Copy)]
struct PendingThumbnail {
    /// Listing cutoff that still includes the asset: its upload time when known, otherwise
    /// the start of the window it was first listed in.
    since: DateTime<Utc>,
    /// When the monitor first saw it, for [`MAX_PENDING_THUMBNAIL_WAIT`].
    first_seen: DateTime<Utc>,
}

/// What the poll loop remembers between polls.
#[derive(Debug, Default)]
struct PollState {
    /// Assets already queued (or handled by the batch pass); never queued again.
    known_assets: HashSet<Uuid>,
    /// `true` until the first poll has set [`Self::last_poll_time`].
    is_first_poll: bool,
    /// Start of the last poll whose listing was complete.
    last_poll_time: Option<DateTime<Utc>>,
    /// Uploads listed without a thumbnail. While any is waiting, every listing reaches back to
    /// the oldest one's [`PendingThumbnail::since`], so it is seen once the thumbnail exists.
    pending: HashMap<Uuid, PendingThumbnail>,
}

impl PollState {
    fn new(known_assets: HashSet<Uuid>, watermark: Option<DateTime<Utc>>) -> Self {
        Self {
            known_assets,
            is_first_poll: watermark.is_none(),
            last_poll_time: watermark,
            pending: HashMap::new(),
        }
    }

    /// Adds assets the batch listing found without a thumbnail. Only those with a known
    /// upload time inside [`MAX_PENDING_THUMBNAIL_WAIT`] are kept: anything older is an asset
    /// whose thumbnail job failed, which batch mode skips as well.
    fn seed_pending(&mut self, pending: &[PendingAsset], now: DateTime<Utc>) {
        for asset in pending {
            let Some(created_at) = asset.created_at else {
                continue;
            };
            if now.signed_duration_since(created_at) < MAX_PENDING_THUMBNAIL_WAIT
                && !self.known_assets.contains(&asset.id)
            {
                self.pending.insert(
                    asset.id,
                    PendingThumbnail {
                        since: created_at,
                        first_seen: now,
                    },
                );
            }
        }
    }

    /// The `createdAfter` cutoff for a poll starting at `poll_started`: the last complete poll
    /// minus two intervals (uploads finishing just before a poll are not missed), reaching
    /// further back for any upload still waiting for its thumbnail.
    fn listing_cutoff(
        &self,
        poll_started: DateTime<Utc>,
        poll_interval_secs: u32,
    ) -> DateTime<Utc> {
        let buffer = TimeDelta::seconds(i64::from(poll_interval_secs).saturating_mul(2));
        let regular = self
            .last_poll_time
            .unwrap_or(poll_started)
            .checked_sub_signed(buffer)
            .unwrap_or(poll_started);
        // One second of slack: `createdAfter` is exclusive and timestamps are rounded to ms.
        self.pending
            .values()
            .filter_map(|pending| pending.since.checked_sub_signed(TimeDelta::seconds(1)))
            .fold(regular, DateTime::min)
    }

    /// Updates the waiting list from one listing: assets now listed with a thumbnail leave it,
    /// newly seen ones join it, and those that vanished from a complete listing (deleted or
    /// trashed) or waited longer than [`MAX_PENDING_THUMBNAIL_WAIT`] are dropped.
    fn update_pending(
        &mut self,
        listed_pending: &[PendingAsset],
        listing_complete: bool,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) {
        if listing_complete {
            let still_pending: HashSet<Uuid> =
                listed_pending.iter().map(|asset| asset.id).collect();
            self.pending.retain(|asset_id, _| {
                let keep = still_pending.contains(asset_id);
                if !keep {
                    debug!(
                        "Asset {asset_id} is no longer listed; stopped waiting for its thumbnail"
                    );
                }
                keep
            });
        }
        for asset in listed_pending {
            if self.known_assets.contains(&asset.id) {
                continue;
            }
            self.pending
                .entry(asset.id)
                .or_insert_with(|| PendingThumbnail {
                    since: asset.created_at.unwrap_or(cutoff),
                    first_seen: now,
                });
        }
        self.pending.retain(|asset_id, pending| {
            let keep = now.signed_duration_since(pending.first_seen) < MAX_PENDING_THUMBNAIL_WAIT;
            if !keep {
                warn!(
                    "Gave up on asset {asset_id}: Immich has not generated its thumbnail after {} hours. Check Immich's thumbnail job; the next batch or combined run picks it up once the thumbnail exists",
                    MAX_PENDING_THUMBNAIL_WAIT.num_hours()
                );
            }
            keep
        });
        if !self.pending.is_empty() {
            debug!(
                "{} new asset(s) waiting for Immich to generate a thumbnail",
                self.pending.len()
            );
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
    /// Caps how many assets are downloaded and analyzed at once (`--max-concurrent`), shared
    /// with the batch pass in combined mode.
    slots: Arc<Slots>,
    /// Batch-style progress for the current burst of uploads, and the idle status lines.
    progress: Arc<Mutex<MonitorBurst>>,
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

async fn handle_api_poll(state: &mut PollState, config: &MonitorConfig, bg_ctx: &BackgroundCtx) {
    let poll_started = Utc::now();
    // The first poll only sets the watermark. Listing the whole library here would duplicate
    // the batch pass in combined mode, and every later poll filters by `createdAfter` anyway,
    // so pre-existing assets can never show up as "new". Later polls look back two intervals,
    // so uploads from just before startup are still picked up.
    if state.is_first_poll {
        state.is_first_poll = false;
        state.last_poll_time = Some(poll_started);
        info!(
            "Watching for assets uploaded after {}",
            poll_started
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
        );
        return;
    }

    let cutoff = state.listing_cutoff(poll_started, config.api_poll_interval);
    let since_iso = cutoff.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let listing = match bg_ctx
        .immich_api_provider
        .list_assets(Some(&since_iso))
        .await
    {
        Ok(listing) => listing,
        Err(err) => {
            error!("API polling failed: {}", err.user_message());
            return;
        }
    };

    let mut queued = 0_usize;
    for asset in &listing.assets {
        state.pending.remove(&asset.id);
        if state.known_assets.contains(&asset.id) {
            continue;
        }
        if spawn_processing(config, bg_ctx, asset.id) {
            state.known_assets.insert(asset.id);
            queued = queued.saturating_add(1);
            debug!(
                "{}",
                rust_i18n::t!(
                    "monitor.api_asset_queued",
                    asset_id = bg_ctx.immich_api_provider.asset_label(&asset.id)
                )
            );
        }
    }
    if queued > 0 {
        let in_run = lock(&bg_ctx.progress)
            .burst()
            .map_or(0, |burst| burst.total);
        info!(
            "{}",
            rust_i18n::t!(
                "monitor.new_assets_detected",
                count = queued,
                total = in_run
            )
        );
    }
    state.update_pending(
        &listing.pending,
        listing.failed_keys == 0,
        cutoff,
        poll_started,
    );

    // Keep the window open while a key's listing fails, so its new assets are picked up once it
    // recovers — but not forever.
    let keep_window = listing.failed_keys > 0
        && state
            .last_poll_time
            .is_some_and(|last| poll_started.signed_duration_since(last) < MAX_LISTING_LAG);
    if keep_window {
        warn!(
            "{} API key(s) failed to list assets; re-checking the same time window on the next poll",
            listing.failed_keys
        );
    } else {
        state.last_poll_time = Some(poll_started);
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
                    asset_id = bg_ctx.immich_api_provider.asset_label(&asset_id),
                    attempt = failures,
                    max = config.monitor_retry_attempts
                )
            );
        }
    }
}

/// Spawns a background task that processes `asset_id`.
///
/// The task waits for a free slot in [`BackgroundCtx::slots`] before touching Immich, so at
/// most `max_concurrent` assets are in flight; the rest queue cheaply (no image held). The
/// asset is added to the progress total here, before the task can finish, so the count never
/// runs ahead of the total.
///
/// Returns `false` (and does nothing) if the asset is already being processed or queued.
fn spawn_processing(config: &MonitorConfig, bg_ctx: &BackgroundCtx, asset_id: Uuid) -> bool {
    if !lock(&bg_ctx.processing_assets).insert(asset_id) {
        return false;
    }
    lock(&bg_ctx.progress).add(1);

    let task_ctx = bg_ctx.clone();
    let task_config = config.clone();
    tokio::spawn(async move {
        let _permit = task_ctx.slots.acquire(Lane::Monitor).await;
        // Started after the slot is acquired, so queueing time is not counted.
        let started = std::time::Instant::now();
        let result = process_monitored_asset(&task_config, &task_ctx, asset_id).await;
        lock(&task_ctx.processing_assets).remove(&asset_id);
        let message = outcome_message(
            &task_ctx.immich_api_provider.asset_label(&asset_id),
            result.as_ref().err(),
            started.elapsed(),
        );
        let caught_up = lock(&task_ctx.progress).finish_one(
            &message,
            result.as_ref().err().is_some_and(is_skip),
            std::time::Instant::now(),
            chrono::Local::now(),
        );
        record_outcome(&task_config, &task_ctx, asset_id, result);
        if let Some(line) = caught_up {
            info!("{line}");
        }
    });
    true
}

/// Runs [`process_new_asset`] with the monitor's settings.
async fn process_monitored_asset(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
) -> Result<(), AnalysisError> {
    let ctx = ProcessingContext::new(
        &bg_ctx.immich_api_provider,
        &bg_ctx.prompt,
        &bg_ctx.host_manager,
        config.overwrite_policy,
        config.enrich_prompt,
        config.preserve_human,
        config.disable_ai_wrapper,
    )
    .with_tag_limit(config.tag_limit);

    process_new_asset(&ctx, asset_id, config.thumbnail_size, &bg_ctx.progress).await
}

/// Logs the result of a processing task and schedules a retry for transient failures.
fn record_outcome(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
    result: Result<(), AnalysisError>,
) {
    let label = bg_ctx.immich_api_provider.asset_label(&asset_id);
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
        // The progress line already said `Error processing …`; this keeps failures findable
        // at the error level.
        if !err.is_silent_background_error() {
            error!(
                "Background processing error for: {label}: {}",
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
                asset_id = label,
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
            asset_id = label,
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
        matchers::{method, path, path_regex},
    };

    fn monitor_config(max_concurrent: usize) -> MonitorConfig {
        MonitorConfig {
            overwrite_policy: OverwritePolicy::All,
            api_poll_interval: 10,
            monitor_retry_attempts: 0,
            enrich_prompt: false,
            tag_limit: 0,
            preserve_human: false,
            disable_ai_wrapper: false,
            thumbnail_size: ThumbnailSize::Thumbnail,
            max_concurrent,
        }
    }

    fn host_manager() -> Arc<HostManager> {
        Arc::new(HostManager::new(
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
        ))
    }

    fn background(immich: &MockServer, max_concurrent: usize) -> BackgroundCtx {
        BackgroundCtx {
            immich_api_provider: Arc::new(
                ApiProvider::new(&immich.uri(), &["key".to_owned()]).expect("valid provider"),
            ),
            prompt: "describe".to_owned(),
            host_manager: host_manager(),
            processing_assets: Arc::default(),
            retries: Arc::default(),
            slots: Slots::new(max_concurrent),
            progress: Arc::new(Mutex::new(MonitorBurst::new(10))),
        }
    }

    fn search_page(id: Uuid, thumbhash: Option<&str>, created_at: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "assets": {
                "items": [{ "id": id, "thumbhash": thumbhash, "createdAt": created_at }],
                "nextPage": null
            }
        }))
    }

    fn created_after(request: &wiremock::Request) -> DateTime<Utc> {
        let body: serde_json::Value =
            serde_json::from_slice(&request.body).expect("search body is JSON");
        let since = body
            .get("createdAfter")
            .and_then(serde_json::Value::as_str)
            .expect("incremental listing sets createdAfter");
        DateTime::parse_from_rfc3339(since)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    /// The first poll only records the start time: no full-library listing (combined mode's
    /// batch pass already does that), and nothing is processed.
    #[tokio::test]
    async fn first_poll_sets_the_watermark_without_listing_the_library() {
        let immich = MockServer::start().await;
        let config = monitor_config(1);
        let bg_ctx = background(&immich, 1);

        let mut state = PollState::new(HashSet::new(), None);
        handle_api_poll(&mut state, &config, &bg_ctx).await;

        assert!(!state.is_first_poll);
        assert!(state.last_poll_time.is_some(), "watermark recorded");
        assert!(state.known_assets.is_empty());
        let requests = immich
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(requests.is_empty(), "no Immich listing on the first poll");
    }

    /// An upload listed before its thumbnail exists is remembered, the next listing reaches back
    /// to its upload time even though the regular window has moved on, and it is queued once
    /// the thumbnail shows up.
    #[tokio::test]
    async fn uploads_without_a_thumbnail_are_queued_once_it_exists() {
        let immich = MockServer::start().await;
        let asset = Uuid::from_u128(7);
        let uploaded = Utc::now() - TimeDelta::minutes(30);
        let uploaded_iso = uploaded.to_rfc3339();
        Mock::given(method("POST"))
            .and(path("/api/search/metadata"))
            .respond_with(search_page(asset, None, &uploaded_iso))
            .up_to_n_times(1)
            .mount(&immich)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/search/metadata"))
            .respond_with(search_page(asset, Some("hash"), &uploaded_iso))
            .mount(&immich)
            .await;

        let config = monitor_config(1);
        let bg_ctx = background(&immich, 1);
        let mut state = PollState::new(HashSet::new(), Some(Utc::now()));

        handle_api_poll(&mut state, &config, &bg_ctx).await;
        assert!(
            state.pending.contains_key(&asset),
            "waiting for its thumbnail"
        );
        assert!(
            !state.known_assets.contains(&asset),
            "not queued without a thumbnail"
        );

        handle_api_poll(&mut state, &config, &bg_ctx).await;
        assert!(
            state.known_assets.contains(&asset),
            "queued once the thumbnail exists"
        );
        assert!(state.pending.is_empty());

        let searches: Vec<_> = immich
            .received_requests()
            .await
            .expect("request recording enabled")
            .into_iter()
            .filter(|request| request.url.path() == "/api/search/metadata")
            .collect();
        let second = searches.get(1).expect("two listings");
        assert!(
            created_after(second) < uploaded,
            "the second listing must still include the 30-minute-old upload"
        );
    }

    #[test]
    fn pending_assets_leave_when_deleted_or_after_the_wait_limit() {
        let now = Utc::now();
        let deleted = Uuid::from_u128(1);
        let expired = Uuid::from_u128(2);
        let mut state = PollState::new(HashSet::new(), Some(now));
        state.pending.insert(
            deleted,
            PendingThumbnail {
                since: now,
                first_seen: now,
            },
        );
        state.pending.insert(
            expired,
            PendingThumbnail {
                since: now,
                first_seen: now - MAX_PENDING_THUMBNAIL_WAIT - TimeDelta::minutes(1),
            },
        );
        let still_listed = [PendingAsset {
            id: expired,
            created_at: None,
        }];

        // An incomplete listing (a key failed) proves nothing about deletions.
        state.update_pending(&still_listed, false, now, now);
        assert!(state.pending.contains_key(&deleted));
        assert!(
            !state.pending.contains_key(&expired),
            "gave up after the wait limit"
        );

        state.update_pending(&[], true, now, now);
        assert!(state.pending.is_empty(), "no longer listed means deleted");
    }

    #[test]
    fn listing_cutoff_reaches_back_to_the_oldest_pending_upload() {
        let now = Utc::now();
        let mut state = PollState::new(HashSet::new(), Some(now));
        assert_eq!(state.listing_cutoff(now, 10), now - TimeDelta::seconds(20));

        let uploaded = now - TimeDelta::hours(2);
        state.pending.insert(
            Uuid::from_u128(1),
            PendingThumbnail {
                since: uploaded,
                first_seen: now,
            },
        );
        assert_eq!(
            state.listing_cutoff(now, 10),
            uploaded - TimeDelta::seconds(1)
        );
    }

    #[test]
    fn startup_pending_assets_are_seeded_only_when_recent() {
        let now = Utc::now();
        let recent = Uuid::from_u128(1);
        let old = Uuid::from_u128(2);
        let unknown_age = Uuid::from_u128(3);
        let known = Uuid::from_u128(4);
        let mut state = PollState::new(HashSet::from([known]), Some(now));
        state.seed_pending(
            &[
                PendingAsset {
                    id: recent,
                    created_at: Some(now - TimeDelta::minutes(5)),
                },
                PendingAsset {
                    id: old,
                    created_at: Some(now - TimeDelta::days(30)),
                },
                PendingAsset {
                    id: unknown_age,
                    created_at: None,
                },
                PendingAsset {
                    id: known,
                    created_at: Some(now),
                },
            ],
            now,
        );
        assert_eq!(
            state.pending.keys().copied().collect::<Vec<_>>(),
            vec![recent]
        );
    }

    /// A described asset is skipped after the metadata check, without downloading its thumbnail.
    #[tokio::test]
    async fn skipped_assets_are_not_downloaded() {
        let immich = MockServer::start().await;
        let asset = Uuid::from_u128(9);
        Mock::given(method("GET"))
            .and(path(format!("/api/assets/{asset}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "exifInfo": { "description": "Written by a person" }
            })))
            .mount(&immich)
            .await;
        let bg_ctx = background(&immich, 1);
        let ctx = ProcessingContext::new(
            &bg_ctx.immich_api_provider,
            "describe",
            &bg_ctx.host_manager,
            OverwritePolicy::None,
            false,
            false,
            false,
        );

        let result =
            process_new_asset(&ctx, asset, ThumbnailSize::Thumbnail, &bg_ctx.progress).await;
        assert!(
            matches!(result, Err(AnalysisError::AlreadyProcessed { .. })),
            "a skip is reported like in batch mode: {result:?}"
        );
        assert!(
            !result.as_ref().expect_err("skipped").is_retryable(),
            "and never retried"
        );

        let requests = immich
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(
            requests
                .iter()
                .all(|request| !request.url.path().ends_with("/thumbnail")),
            "no thumbnail download for a skipped asset"
        );
    }

    /// Monitor mode must start at most `max_concurrent` assets at once, however many are queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn monitor_mode_caps_in_flight_assets_at_max_concurrent() {
        let immich = MockServer::start().await;
        // Slow metadata lookups keep every started task "in flight" while we count.
        Mock::given(method("GET"))
            .and(path_regex("^/api/assets/[^/]+$"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(800)))
            .mount(&immich)
            .await;

        let config = monitor_config(2);
        let bg_ctx = background(&immich, config.max_concurrent);

        for id in 1..=6_u128 {
            assert!(spawn_processing(&config, &bg_ctx, Uuid::from_u128(id)));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = immich
            .received_requests()
            .await
            .expect("request recording enabled")
            .len();
        assert_eq!(started, 2, "only max_concurrent assets may start at once");
        assert_eq!(
            lock(&bg_ctx.processing_assets).len(),
            6,
            "the rest stay queued"
        );
    }
}
