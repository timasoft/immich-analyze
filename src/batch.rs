//! Batch mode: process all existing assets and print the final summary.

use crate::{
    args::Args,
    error::AnalysisError,
    immich_api::ApiProvider,
    progress::Indicator,
    runner::{BatchEntry, Runner},
    utils::shutdown_signal,
};
use uuid::Uuid;

/// Processes every existing asset in the Immich library and prints the final summary.
///
/// # Errors
/// Returns an error if discovering library assets or submitting the batch fails.
pub async fn run(
    args: &Args,
    immich_api_provider: &ApiProvider,
    runner: Runner,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", rust_i18n::t!("main.processing_existing_images"));

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    let assets = tokio::select! {
        assets = immich_api_provider.get_assets() => assets?,
        () = &mut shutdown => {
            println!("{}", rust_i18n::t!("main.batch_interrupted"));
            return Ok(());
        }
    };

    println!(
        "{}",
        rust_i18n::t!("main.images_to_process", count = assets.len().to_string())
    );

    let progress = Indicator::new(
        assets.len() as u64,
        &rust_i18n::t!("progress.processing_complete"),
    );

    let results = tokio::select! {
        results = runner.analyze_batch(assets, progress) => results?,
        () = &mut shutdown => {
            println!("{}", rust_i18n::t!("main.batch_interrupted"));
            return Ok(());
        }
    };

    if args.no_final_output {
        println!("{}", rust_i18n::t!("main.asset_descriptions_updated"));
    } else {
        display_results(&results, args.max_concurrent > 1);
    }
    Ok(())
}

fn display_results(results: &[BatchEntry], use_sorting: bool) {
    println!("{}", rust_i18n::t!("main.analysis_results"));
    println!("{}", "-".repeat(31));
    let mut successful = 0_u32;
    let mut failed = 0_u32;
    let mut skipped = 0_u32;
    let mut blocked = 0_u32;
    let mut output_lines = Vec::new();
    for (asset_id, result) in results {
        match result {
            Ok(Ok(analysis)) => {
                successful = successful.saturating_add(1);
                output_lines.push(format!(
                    "{} [{}] {}\n{}",
                    rust_i18n::t!("status.success"),
                    asset_id,
                    analysis.description,
                    "-".repeat(80)
                ));
            }
            Ok(Err(err)) => {
                let (count_increment, line) = handle_error_result(asset_id, err);
                match count_increment {
                    "success" => successful = successful.saturating_add(1),
                    "failed" => failed = failed.saturating_add(1),
                    "skipped" => skipped = skipped.saturating_add(1),
                    "blocked" => blocked = blocked.saturating_add(1),
                    _ => {}
                }
                output_lines.push(line);
            }
            Err(err) => {
                failed = failed.saturating_add(1);
                output_lines.push(format!(
                    "{} [{}] {}\n{}",
                    rust_i18n::t!("status.error"),
                    asset_id,
                    err.user_message(),
                    "-".repeat(80)
                ));
            }
        }
    }
    if use_sorting {
        output_lines.sort();
    }
    for line in output_lines {
        println!("{line}");
    }
    print_statistics(successful, failed, skipped, blocked);
}

fn handle_error_result(asset_id: &Uuid, error: &AnalysisError) -> (&'static str, String) {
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
    println!("{}", rust_i18n::t!("main.statistics"));
    println!(
        "{}",
        rust_i18n::t!("main.successful", count = successful.to_string())
    );
    println!(
        "{}",
        rust_i18n::t!("main.failed", count = failed.to_string())
    );
    if skipped > 0 {
        println!(
            "{}",
            rust_i18n::t!("main.skipped", count = skipped.to_string())
        );
    }
    if blocked > 0 {
        println!(
            "{}",
            rust_i18n::t!("main.blocked", count = blocked.to_string())
        );
        println!("{}", rust_i18n::t!("main.blocked_hint"));
    }
    println!(
        "{}",
        rust_i18n::t!("main.total_processed", count = total.to_string())
    );
    println!("{}", rust_i18n::t!("main.asset_descriptions_updated"));
    if failed > 0 {
        print_error_recommendations();
    }
}

fn print_error_recommendations() {
    println!("{}", rust_i18n::t!("main.error_recommendations"));
    println!("• {}", rust_i18n::t!("recommendation.check_service_status"));
    println!("• {}", rust_i18n::t!("recommendation.check_file_sizes"));
    println!("• {}", rust_i18n::t!("recommendation.reduce_concurrency"));
    println!("• {}", rust_i18n::t!("recommendation.use_monitor_mode"));
    println!("• {}", rust_i18n::t!("recommendation.check_ai_servers"));
}
