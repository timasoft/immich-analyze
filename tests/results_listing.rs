//! Tests for the end-of-batch results list: described assets are counted, failed and blocked
//! assets are listed up to a limit, and everything left out goes to debug level.

use immich_analyze::{
    asset_processing::{RESULTS_LIST_LIMIT, results_listing},
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
};
use uuid::Uuid;

type Results = Vec<(String, Result<ImageAnalysisResult, AnalysisError>)>;

fn described(n: u128) -> (String, Result<ImageAnalysisResult, AnalysisError>) {
    let asset_id = Uuid::from_u128(n);
    (
        asset_id.to_string(),
        Ok(ImageAnalysisResult {
            asset_id,
            description: format!("photo {n}"),
        }),
    )
}

fn failed(n: u128) -> (String, Result<ImageAnalysisResult, AnalysisError>) {
    (
        Uuid::from_u128(n).to_string(),
        Err(AnalysisError::AiRequestTimeout),
    )
}

fn skipped(n: u128) -> (String, Result<ImageAnalysisResult, AnalysisError>) {
    let asset_id = Uuid::from_u128(n);
    (
        asset_id.to_string(),
        Err(AnalysisError::AlreadyProcessed { asset_id }),
    )
}

#[test]
fn described_assets_are_counted_not_listed() {
    let results: Results = (1..=5_000).map(described).chain([skipped(9_000)]).collect();

    let listing = results_listing(&results, true);

    assert_eq!(listing.counts.successful, 5_000);
    assert_eq!(listing.counts.skipped, 1);
    assert_eq!(listing.info.len(), 2, "{:?}", listing.info);
    assert!(
        listing
            .info
            .first()
            .is_some_and(|line| line.ends_with("5000 asset(s) described; the descriptions are in Immich (RUST_LOG=debug lists them here)")),
        "{:?}",
        listing.info
    );
    assert!(
        listing
            .info
            .get(1)
            .is_some_and(|line| line.contains("1 skipped asset(s) not listed"))
    );
    assert_eq!(
        listing.debug.len(),
        5_000,
        "each description is still at debug"
    );
}

#[test]
fn failures_are_listed_up_to_the_limit() {
    let extra = 250;
    let results: Results = (1..=(RESULTS_LIST_LIMIT as u128 + extra))
        .map(failed)
        .collect();

    let listing = results_listing(&results, true);

    assert_eq!(listing.info.len(), RESULTS_LIST_LIMIT + 1);
    assert_eq!(
        listing.info.last().map(String::as_str),
        Some("… and 250 more failed asset(s) not listed (RUST_LOG=debug lists all)")
    );
    assert_eq!(listing.debug.len(), 250);
    assert_eq!(listing.counts.failed, 350);
}

#[test]
fn a_short_list_is_shown_in_full() {
    let results: Results = vec![failed(1), failed(2), skipped(3)];
    let listing = results_listing(&results, false);
    assert_eq!(listing.info.len(), 3, "two failures and the skip note");
    assert!(listing.debug.is_empty());
}
