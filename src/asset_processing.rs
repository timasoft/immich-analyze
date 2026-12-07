use crate::{
    args::ThumbnailSize,
    config::ProcessingContext,
    error::AnalysisError,
    health::mark_activity,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, AssetRef},
    progress::{Indicator, format_duration},
    prompt_enricher::enrich_prompt_if_needed,
    slots::{Lane, Slots},
    utils::{
        OverwriteDecision, blocked_marker_text, build_final_description, check_overwrite_policy,
    },
};
use bytes::Bytes;
use futures::stream::{self, StreamExt as _};
use log::{debug, info};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Runs one batch asset: checks the overwrite policy first and downloads the thumbnail only
/// when the asset is going to be analyzed, so skipped assets cost a single metadata request.
async fn process_asset_with_existing_check(
    ctx: &ProcessingContext<'_>,
    asset_id: Uuid,
    thumbnail_size: ThumbnailSize,
    progress: &Mutex<Indicator>,
) -> Result<ImageAnalysisResult, AnalysisError> {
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
    progress.lock().await.set_message(&rust_i18n::t!(
        "progress.processing",
        asset_id = ctx.immich_api_provider.asset_label(&asset_id)
    ));

    process_asset(ctx, image_data, asset_id, existing_description).await
}

async fn process_asset(
    ctx: &ProcessingContext<'_>,
    image_data: Bytes,
    asset_id: Uuid,
    existing_description: Option<String>,
) -> Result<ImageAnalysisResult, AnalysisError> {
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
        return Err(AnalysisError::PermanentlyRejected {
            asset_id: analysis.asset_id,
            reason: analysis.description,
        });
    }

    Ok(analysis)
}

/// The progress message for one finished asset, shared by batch and monitor mode.
///
/// `Finished processing: … (took 41s)`, `Skipped: …` (already described, deleted, or
/// permanently rejected) or `Error processing …: …`.
#[must_use]
pub fn outcome_message(label: &str, error: Option<&AnalysisError>, elapsed: Duration) -> String {
    match error {
        None => rust_i18n::t!(
            "progress.finished",
            asset_id = label,
            elapsed = format_duration(elapsed)
        ),
        Some(err) if is_skip(err) => rust_i18n::t!("progress.skipped", asset_id = label),
        Some(err) => rust_i18n::t!(
            "progress.error",
            asset_id = label,
            error = err.user_message()
        ),
    }
    .into_owned()
}

/// Whether `err` means the asset was skipped rather than failed: it already has a
/// description, no longer exists, or was permanently rejected by the provider before.
#[must_use]
pub const fn is_skip(err: &AnalysisError) -> bool {
    matches!(
        err,
        AnalysisError::AlreadyProcessed { .. }
            | AnalysisError::AssetNotFound { .. }
            | AnalysisError::PermanentlyRejected { .. }
    )
}

/// Processes `assets` with at most `args.max_concurrent` in flight.
pub async fn process_assets_concurrently(
    assets: Vec<AssetRef>,
    immich_api_provider: &ApiProvider,
    args: &crate::args::Args,
    progress: Arc<Mutex<Indicator>>,
    host_manager: Arc<HostManager>,
) -> Vec<(String, Result<ImageAnalysisResult, AnalysisError>)> {
    process_assets_concurrently_with_slots(
        assets,
        immich_api_provider,
        args,
        progress,
        host_manager,
        None,
    )
    .await
}

/// Like [`process_assets_concurrently`], but every asset first waits for a [`Lane::Batch`] slot
/// from `slots`.
///
/// Combined mode shares one [`Slots`] between the batch pass and the monitor, so both together
/// stay within `--max-concurrent` and take turns when both have work.
pub async fn process_assets_concurrently_with_slots(
    assets: Vec<AssetRef>,
    immich_api_provider: &ApiProvider,
    args: &crate::args::Args,
    progress: Arc<Mutex<Indicator>>,
    host_manager: Arc<HostManager>,
    slots: Option<Arc<Slots>>,
) -> Vec<(String, Result<ImageAnalysisResult, AnalysisError>)> {
    stream::iter(assets.into_iter().map(|asset| {
        let asset_slots = slots.clone();
        let prompt = args.prompt.clone();
        let progress_clone = Arc::clone(&progress);
        let overwrite_policy = args.effective_overwrite_policy();
        let asset_id = asset.id;
        let host_manager_clone = Arc::clone(&host_manager);

        async move {
            let _permit = match asset_slots {
                Some(shared) => Some(shared.acquire(Lane::Batch).await),
                None => None,
            };
            mark_activity();
            // Started after the slot is acquired, so queueing time is not counted.
            let started = Instant::now();
            let ctx = ProcessingContext::new(
                immich_api_provider,
                &prompt,
                &host_manager_clone,
                overwrite_policy,
                args.enrich_prompt,
                args.preserve_human,
                args.disable_ai_wrapper,
            )
            .with_tag_limit(args.limit_tags);

            let result = process_asset_with_existing_check(
                &ctx,
                asset_id,
                args.thumbnail_size,
                &progress_clone,
            )
            .await;
            let message = outcome_message(
                &immich_api_provider.asset_label(&asset_id),
                result.as_ref().err(),
                started.elapsed(),
            );
            let mut progress = progress_clone.lock().await;
            // Skips (most of the library on every restart) only show up in the throttled
            // progress line, so they cannot flood the log; see `SKIP_PROGRESS_INTERVAL`.
            if result.as_ref().err().is_some_and(is_skip) {
                progress.inc_quiet(&message, Instant::now());
            } else {
                progress.set_message_and_inc(&message);
            }
            drop(progress);
            (asset_id.to_string(), result)
        }
    }))
    .buffer_unordered(args.max_concurrent)
    .collect::<Vec<_>>()
    .await
}

/// Outcome counts for one Immich key (or the whole run).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RunCounts {
    pub successful: u32,
    pub failed: u32,
    pub skipped: u32,
    pub blocked: u32,
}

impl RunCounts {
    /// Adds one result in `category` (`success`, `failed`, `skipped` or `blocked`).
    pub const fn record(&mut self, category: &str) {
        match category.as_bytes() {
            b"success" => self.successful = self.successful.saturating_add(1),
            b"failed" => self.failed = self.failed.saturating_add(1),
            b"skipped" => self.skipped = self.skipped.saturating_add(1),
            b"blocked" => self.blocked = self.blocked.saturating_add(1),
            _ => {}
        }
    }

    /// The sum of `self` and `other`.
    #[must_use]
    pub const fn plus(self, other: &Self) -> Self {
        Self {
            successful: self.successful.saturating_add(other.successful),
            failed: self.failed.saturating_add(other.failed),
            skipped: self.skipped.saturating_add(other.skipped),
            blocked: self.blocked.saturating_add(other.blocked),
        }
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        [self.successful, self.failed, self.skipped, self.blocked]
            .into_iter()
            .map(u64::from)
            .sum()
    }
}

/// Tallies batch results per owning Immich user (see [`ApiProvider::asset_owner_label`]).
/// Empty with a single key, where the overall statistics already say everything.
#[must_use]
pub fn counts_per_owner(
    results: &[(String, Result<ImageAnalysisResult, AnalysisError>)],
    immich_api_provider: &ApiProvider,
) -> BTreeMap<String, RunCounts> {
    let mut per_owner: BTreeMap<String, RunCounts> = BTreeMap::new();
    for (asset_id, result) in results {
        let Some(owner) = Uuid::parse_str(asset_id)
            .ok()
            .and_then(|id| immich_api_provider.asset_owner_label(&id))
        else {
            continue;
        };
        per_owner
            .entry(owner)
            .or_default()
            .record(result_category(asset_id, result));
    }
    per_owner
}

/// How one batch result is counted: `success`, `failed`, `skipped` or `blocked`.
#[must_use]
pub fn result_category(
    asset_id: &str,
    result: &Result<ImageAnalysisResult, AnalysisError>,
) -> &'static str {
    match result {
        Ok(_) => "success",
        Err(err) => handle_error_result(asset_id, err).0,
    }
}

pub fn display_results(
    results: &[(String, Result<ImageAnalysisResult, AnalysisError>)],
    use_sorting: bool,
    immich_api_provider: &ApiProvider,
) {
    info!("{}", rust_i18n::t!("main.analysis_results"));
    info!("{}", "-".repeat(31));
    let listing = results_listing(results, use_sorting);
    for line in &listing.debug {
        debug!("{line}");
    }
    for line in &listing.info {
        info!("{line}");
    }
    let counts = listing.counts;
    print_statistics(
        counts.successful,
        counts.failed,
        counts.skipped,
        counts.blocked,
    );
    print_owner_statistics(&counts_per_owner(results, immich_api_provider));
}

/// How many failed and how many blocked assets the results list shows at most; the rest are
/// counted in one line (and listed with `RUST_LOG=debug`).
pub const RESULTS_LIST_LIMIT: usize = 100;

/// What the end-of-batch results list logs, split by level.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResultsListing {
    /// Logged at info: up to [`RESULTS_LIST_LIMIT`] failed and blocked assets each, and one
    /// count line each for described assets, failed/blocked assets past the limit, and
    /// skipped assets.
    pub info: Vec<String>,
    /// Logged at debug only: every described asset with its description, and the failed and
    /// blocked assets past the limit.
    pub debug: Vec<String>,
    /// Counts by outcome, for the statistics.
    pub counts: RunCounts,
}

/// Builds the end-of-batch results list.
///
/// Listing every asset at info level printed a line (with its description) per described
/// asset, which for a pass that described thousands of photos goes over the systemd
/// journal's rate limit, and the journal then drops the end of the log, statistics included.
/// Described assets are therefore only counted (their descriptions are in Immich), and failed
/// and blocked assets, the ones that may need attention, are listed up to
/// [`RESULTS_LIST_LIMIT`] each. Everything left out is still logged at debug level.
#[must_use]
pub fn results_listing(
    results: &[(String, Result<ImageAnalysisResult, AnalysisError>)],
    use_sorting: bool,
) -> ResultsListing {
    let mut counts = RunCounts::default();
    let mut described = Vec::new();
    let mut failed = Vec::new();
    let mut blocked = Vec::new();
    for (asset_id, result) in results {
        match result {
            Ok(analysis) => {
                counts.record("success");
                described.push(format!(
                    "{} [{}] {}\n{}",
                    rust_i18n::t!("status.success"),
                    asset_id,
                    analysis.description,
                    "-".repeat(80)
                ));
            }
            Err(err) => {
                let (category, line) = handle_error_result(asset_id, err);
                counts.record(category);
                match category {
                    "success" => described.push(line),
                    "failed" => failed.push(line),
                    "blocked" => blocked.push(line),
                    // Skipped assets are only counted.
                    _ => {}
                }
            }
        }
    }
    if use_sorting {
        described.sort();
        failed.sort();
        blocked.sort();
    }

    let mut listing = ResultsListing {
        counts,
        ..ResultsListing::default()
    };
    if !described.is_empty() {
        listing.info.push(format!(
            "{} {} asset(s) described; the descriptions are in Immich (RUST_LOG=debug lists them here)",
            rust_i18n::t!("status.success"),
            described.len()
        ));
        listing.debug.append(&mut described);
    }
    for (lines, what) in [(failed, "failed"), (blocked, "blocked")] {
        let mut lines = lines;
        let rest = lines.split_off(lines.len().min(RESULTS_LIST_LIMIT));
        listing.info.append(&mut lines);
        if !rest.is_empty() {
            listing.info.push(format!(
                "… and {} more {what} asset(s) not listed (RUST_LOG=debug lists all)",
                rest.len()
            ));
            listing.debug.extend(rest);
        }
    }
    if let Some(note) = skipped_not_listed_note(counts.skipped) {
        listing.info.push(note);
    }
    listing
}

/// The note under the per-asset results saying how many skipped assets were left out,
/// `None` when nothing was skipped.
#[must_use]
pub fn skipped_not_listed_note(skipped: u32) -> Option<String> {
    (skipped > 0).then(|| {
        format!(
            "{} {skipped} skipped asset(s) not listed (already described or no longer in Immich)",
            rust_i18n::t!("status.skipped")
        )
    })
}

/// One summary line per Immich key, e.g.
/// `Melissa Marks: 812 successful, 3 failed, 0 skipped, 0 blocked (815 total)`.
fn print_owner_statistics(per_owner: &BTreeMap<String, RunCounts>) {
    if per_owner.is_empty() {
        return;
    }
    info!("Per Immich key:");
    for (owner, counts) in per_owner {
        info!(
            "  {owner}: {} successful, {} failed, {} skipped, {} blocked ({} total)",
            counts.successful,
            counts.failed,
            counts.skipped,
            counts.blocked,
            counts.total()
        );
    }
}

fn handle_error_result(asset_id: &str, error: &AnalysisError) -> (&'static str, String) {
    match error {
        AnalysisError::AlreadyProcessed { .. } => (
            "skipped",
            format!(
                "{} [{}] {}\n{}",
                rust_i18n::t!("status.skipped"),
                asset_id,
                rust_i18n::t!("main.asset_already_described", asset_id = asset_id),
                "-".repeat(80)
            ),
        ),
        AnalysisError::PermanentlyRejected { reason, .. } => (
            "blocked",
            format!(
                "{} [{}] {}\n{}",
                rust_i18n::t!("status.blocked"),
                asset_id,
                rust_i18n::t!(
                    "error.permanently_rejected",
                    asset_id = asset_id,
                    reason = reason
                ),
                "-".repeat(80)
            ),
        ),
        AnalysisError::AssetNotFound { .. } => (
            "skipped",
            format!(
                "{} [{}] {}\n{}",
                rust_i18n::t!("status.skipped"),
                asset_id,
                rust_i18n::t!("error.asset_not_found_in_library", asset_id = asset_id),
                "-".repeat(80)
            ),
        ),
        _ => (
            "failed",
            format!(
                "{} [{}] {}\n{}",
                rust_i18n::t!("status.error"),
                asset_id,
                error.user_message(),
                "-".repeat(80)
            ),
        ),
    }
}

fn print_statistics(successful: u32, failed: u32, skipped: u32, blocked: u32) {
    #[expect(clippy::arithmetic_side_effects)]
    let total = u64::from(successful) + u64::from(failed) + u64::from(skipped) + u64::from(blocked);
    info!("{}", rust_i18n::t!("main.statistics"));
    info!(
        "{}",
        rust_i18n::t!("main.successful", count = successful.to_string())
    );
    info!(
        "{}",
        rust_i18n::t!("main.failed", count = failed.to_string())
    );
    if skipped > 0 {
        info!(
            "{}",
            rust_i18n::t!("main.skipped", count = skipped.to_string())
        );
    }
    if blocked > 0 {
        info!(
            "{}",
            rust_i18n::t!("main.blocked", count = blocked.to_string())
        );
        info!("{}", rust_i18n::t!("main.blocked_hint"));
    }
    info!(
        "{}",
        rust_i18n::t!("main.total_processed", count = total.to_string())
    );
    info!("{}", rust_i18n::t!("main.asset_descriptions_updated"));
    if failed > 0 {
        print_error_recommendations();
    }
}

fn print_error_recommendations() {
    info!("{}", rust_i18n::t!("main.error_recommendations"));
    info!("• {}", rust_i18n::t!("recommendation.check_service_status"));
    info!("• {}", rust_i18n::t!("recommendation.check_file_sizes"));
    info!("• {}", rust_i18n::t!("recommendation.reduce_concurrency"));
    info!("• {}", rust_i18n::t!("recommendation.use_monitor_mode"));
    info!("• {}", rust_i18n::t!("recommendation.check_ai_servers"));
}
