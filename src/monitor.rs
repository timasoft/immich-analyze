use crate::{error::AnalysisError, health::mark_activity, immich_api::ApiProvider, runner::Runner};
use log::error;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc as tokio_mpsc,
    time::MissedTickBehavior,
};
use uuid::Uuid;

/// Monitor for new assets by polling the Immich API until a stop signal arrives.
///
/// # Panics
/// Panics if the SIGTERM or SIGINT handler cannot be installed,
/// or if the shared in-flight asset set mutex has been poisoned.
pub async fn run(immich_api_provider: Arc<ApiProvider>, api_poll_interval: u32, runner: Runner) {
    let (stop_tx, mut stop_rx) = tokio_mpsc::channel(1);
    // Handle CTRL-C signal
    tokio::spawn(async move {
        let mut sigterm =
            signal(SignalKind::terminate()).expect("Failed to set up SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("Failed to set up SIGINT handler");
        tokio::select! {
            _ = sigterm.recv() => {
                println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGTERM"));
            }
            _ = sigint.recv() => {
                println!("{}", rust_i18n::t!("monitor.stop_signal_received", signal = "SIGINT"));
            }
        }
        let _: Result<(), tokio_mpsc::error::SendError<()>> = stop_tx.send(()).await;
    });

    let bg_ctx = BackgroundCtx {
        immich_api_provider,
        runner,
        processing_assets: Arc::new(Mutex::new(HashSet::<Uuid>::new())),
    };

    println!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
    println!("{}", rust_i18n::t!("monitor.stop_instructions"));

    let mut known_assets: HashSet<Uuid> = HashSet::with_capacity(1 << 16);
    let mut poll_interval =
        tokio::time::interval(Duration::from_secs(u64::from(api_poll_interval)));
    poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut is_first_poll = true;
    let mut last_poll_time: Option<chrono::DateTime<chrono::Utc>> = None;

    loop {
        tokio::select! {
            Some(()) = stop_rx.recv() => {
                println!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
                return;
            }
            _ = poll_interval.tick() => {
                mark_activity();
                handle_api_poll(
                    &mut known_assets,
                    &mut is_first_poll,
                    &mut last_poll_time,
                    api_poll_interval,
                    &bg_ctx,
                )
                .await;
            }
        }
    }
}

#[derive(Clone)]
struct BackgroundCtx {
    immich_api_provider: Arc<ApiProvider>,
    runner: Runner,
    processing_assets: Arc<Mutex<HashSet<Uuid>>>,
}

async fn handle_api_poll(
    known_assets: &mut HashSet<Uuid>,
    is_first_poll: &mut bool,
    last_poll_time: &mut Option<chrono::DateTime<chrono::Utc>>,
    api_poll_interval: u32,
    bg_ctx: &BackgroundCtx,
) {
    let assets_result = if *is_first_poll {
        bg_ctx.immich_api_provider.get_assets().await
    } else {
        #[expect(clippy::arithmetic_side_effects)]
        let buffer_secs = i64::from(api_poll_interval) * 2;
        let since_time = last_poll_time
            .unwrap_or_else(chrono::Utc::now)
            .checked_sub_signed(chrono::Duration::seconds(buffer_secs))
            .unwrap_or_else(chrono::Utc::now);
        let since_iso = since_time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        bg_ctx
            .immich_api_provider
            .get_assets_since_timestamp(&since_iso)
            .await
    };

    match assets_result {
        Ok(assets) => {
            if *is_first_poll {
                for asset in &assets {
                    known_assets.insert(asset.id);
                }
                *is_first_poll = false;
                *last_poll_time = Some(chrono::Utc::now());
                log::info!(
                    "Initial sync complete: {} assets indexed, none processed",
                    assets.len()
                );
            } else {
                for asset in assets {
                    if known_assets.contains(&asset.id) {
                        continue;
                    }
                    {
                        let processing = bg_ctx
                            .processing_assets
                            .lock()
                            .expect("Failed to lock processing assets");
                        if processing.contains(&asset.id) {
                            continue;
                        }
                    }

                    known_assets.insert(asset.id);
                    {
                        let mut processing = bg_ctx
                            .processing_assets
                            .lock()
                            .expect("Failed to lock processing assets");
                        processing.insert(asset.id);
                    }

                    println!(
                        "{}",
                        rust_i18n::t!("monitor.api_asset_queued", asset_id = asset.id.to_string())
                    );

                    let bg_ctx_clone = bg_ctx.clone();
                    let asset_id = asset.id;

                    tokio::spawn(async move {
                        println!(
                            "{}",
                            rust_i18n::t!("monitor.asset_detected", asset_id = asset_id)
                        );

                        let result = bg_ctx_clone.runner.analyze(asset_id).await;

                        {
                            let mut processing = bg_ctx_clone
                                .processing_assets
                                .lock()
                                .expect("Failed to lock processing assets");
                            processing.remove(&asset_id);
                        }

                        let analysis = match result {
                            Ok(pipeline_result) => pipeline_result,
                            Err(err) => {
                                error!(
                                    "Failed to submit asset {asset_id} to the worker: {}",
                                    err.user_message()
                                );
                                return;
                            }
                        };

                        match analysis {
                            Ok(_) => {
                                println!(
                                    "{}",
                                    rust_i18n::t!(
                                        "monitor.processing_success",
                                        asset_id = asset_id
                                    )
                                );
                                println!(
                                    "{}",
                                    rust_i18n::t!(
                                        "monitor.description_updated",
                                        asset_id = asset_id
                                    )
                                );
                            }
                            Err(AnalysisError::AlreadyProcessed { .. }) => {
                                println!(
                                    "{}",
                                    rust_i18n::t!(
                                        "monitor.asset_already_described",
                                        asset_id = asset_id
                                    )
                                );
                            }
                            Err(AnalysisError::PermanentlyRejected { reason, .. }) => {
                                println!(
                                    "{}",
                                    rust_i18n::t!(
                                        "error.permanently_rejected",
                                        asset_id = asset_id,
                                        reason = reason
                                    )
                                );
                            }
                            Err(err) => {
                                if err.is_silent_background_error() {
                                    eprintln!("{}", err.user_message());
                                } else {
                                    error!(
                                        "Background processing error for: {asset_id}: {}",
                                        err.user_message()
                                    );
                                }
                            }
                        }
                    });
                }
                *last_poll_time = Some(chrono::Utc::now());
            }
        }
        Err(err) => {
            error!("API polling failed: {err}");
        }
    }
}
