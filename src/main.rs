#![warn(non_ascii_idents)]

use clap::Parser as _;
use immich_analyze::{
    args::{Args, OverwritePolicy},
    asset_processing::{display_results, process_assets_concurrently_with_slots},
    circuit_breaker::BreakerConfig,
    config::MonitorConfig,
    health,
    host_manager::HostManager,
    immich_api::{ApiProvider, AssetRef},
    monitor::{self, StartState},
    notify,
    progress::{Indicator, format_duration},
    slots::Slots,
    utils::{default_headers, format_error_chain, init_logger, validate_args},
};
use log::{error, info};
use tokio::signal::unix::{SignalKind, signal};

use std::{error::Error, num::NonZeroU32, sync::Arc, time::Duration};

rust_i18n::i18n!("locales", fallback = "en");

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // Timestamped logging for everything, including the user-facing messages below.
    init_logger();

    let args = Args::parse();

    validate_args(&args)?;

    // Installed before any work starts, in every mode. The process usually runs as PID 1 in
    // its container, where SIGTERM without a handler is ignored and `podman stop` has to wait
    // for its timeout and kill it.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    // Start health check HTTP server for Docker HEALTHCHECK
    let health_port = args.health_port;
    let stale_after = health::stale_after(args.timeout);
    tokio::spawn(async move {
        health::start_health_server(health_port, stale_after).await;
    });

    // Dropping `run` on a signal stops batch, monitor and combined mode alike: in-flight AI
    // requests are abandoned, and a description update is a single request, so no asset is
    // left half-written.
    let stopped_by = tokio::select! {
        result = run(&args) => return result,
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
    };
    info!(
        "{}",
        rust_i18n::t!("monitor.stop_signal_received", signal = stopped_by)
    );
    info!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
    Ok(())
}

/// Connects to Immich and the AI hosts, then runs the selected mode.
async fn run(args: &Args) -> Result<(), Box<dyn Error>> {
    let immich_api_provider = {
        let api_url = args
            .immich_api_url
            .as_ref()
            .ok_or("IMMICH_API_URL required. Set via --immich-api-url or IMMICH_API_URL env var")?;
        if args.immich_api_keys.is_empty() {
            return Err("IMMICH_API_KEY required. Set via --immich-api-keys or IMMICH_API_KEY env var (comma-separated for multiple keys)".into());
        }
        let provider = ApiProvider::with_timeout(
            api_url,
            &args.immich_api_keys,
            Duration::from_secs(args.immich_timeout),
        )?;
        if !args.no_wait_for_immich {
            let timeout_display = if args.wait_timeout == 0 {
                "∞".to_owned()
            } else {
                args.wait_timeout.to_string()
            };
            info!(
                "{}",
                rust_i18n::t!("main.waiting_for_immich", timeout = timeout_display)
            );
            provider
                .wait_until_ready(args.wait_timeout, args.wait_retry_interval)
                .await?;
            info!("{}", rust_i18n::t!("main.immich_ready"));
        }
        info!(
            "{}",
            rust_i18n::t!(
                "main.immich_api_connected",
                api_url = api_url,
                key_count = args.immich_api_keys.len().to_string()
            )
        );
        provider.resolve_key_names().await;
        if args.immich_notifications && !args.monitor {
            notify::log_notification_setup(&provider);
        }
        Arc::new(provider)
    };

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .default_headers(default_headers())
        .build()?;
    let host_manager = Arc::new(
        HostManager::new(
            args.hosts.clone(),
            args.interface,
            http_client,
            args.model_name.clone(),
            args.timeout,
            NonZeroU32::new(args.max_retries),
            Duration::from_secs(args.retry_delay_seconds),
            Duration::from_secs(args.unavailable_duration),
            args.api_key.clone(),
            args.max_image_size,
        )
        .with_breaker_config(BreakerConfig {
            failure_threshold: args.breaker_failure_threshold,
            base_cooldown: Duration::from_secs(args.unavailable_duration),
            max_cooldown: Duration::from_secs(args.breaker_max_cooldown),
            rate_limit_backoff: Duration::from_secs(args.retry_delay_seconds),
        }),
    );

    if !args.no_preflight_model_check
        && let Err(err) = host_manager
            .check_model_available_and_mark_unavailable_hosts()
            .await
    {
        let message = rust_i18n::t!(
            "error.model_preflight_check_failed",
            error = err.user_message()
        );
        error!("{message}");
        return Err(message.into());
    }

    if args.combined {
        run_combined_mode(args, immich_api_provider, host_manager).await
    } else if args.monitor {
        run_monitor_mode(
            args,
            immich_api_provider,
            host_manager,
            StartState::default(),
        )
        .await;
        Ok(())
    } else {
        let assets = immich_api_provider.get_assets().await?;
        run_batch_mode(args, &immich_api_provider, host_manager, assets, None).await;
        Ok(())
    }
}

/// Lists the library once, then processes it in the background while monitoring new uploads.
///
/// The monitor starts from the moment just before that listing and knows every listed asset,
/// so nothing uploaded meanwhile is missed and nothing is analyzed twice. Batch and monitor
/// share one `--max-concurrent` limit and take turns when both have work, so a burst of
/// uploads cannot freeze the batch pass.
async fn run_combined_mode(
    args: &Args,
    immich_api_provider: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
) -> Result<(), Box<dyn Error>> {
    info!("{}", rust_i18n::t!("main.combined_mode_activated"));
    let started = chrono::Utc::now();
    let listing = immich_api_provider.list_assets(None).await?;
    let slots = Slots::new(args.max_concurrent);
    let start = StartState {
        known_assets: listing.assets.iter().map(|asset| asset.id).collect(),
        watermark: Some(started),
        pending: listing.pending,
        slots: Some(Arc::clone(&slots)),
    };

    let batch_handle = {
        let args_clone = args.clone();
        let immich_api_provider_clone = Arc::clone(&immich_api_provider);
        let host_manager_clone = Arc::clone(&host_manager);
        let assets = listing.assets;
        tokio::spawn(async move {
            info!("{}", rust_i18n::t!("main.processing_existing_images"));
            run_batch_mode(
                &args_clone,
                &immich_api_provider_clone,
                host_manager_clone,
                assets,
                Some(slots),
            )
            .await;
            info!("{}", rust_i18n::t!("main.batch_mode_completed"));
            // The results dump above is the last thing the batch pass logs; say the container
            // keeps going, so a quiet log does not look stuck.
            info!(
                "{}",
                rust_i18n::t!(
                    "monitor.still_watching",
                    interval = format_duration(Duration::from_secs(u64::from(
                        args_clone.api_poll_interval
                    )))
                )
            );
        })
    };
    info!(
        "{}",
        rust_i18n::t!("main.monitor_mode_started_in_background")
    );
    run_monitor_mode(args, immich_api_provider, host_manager, start).await;
    if let Err(err) = batch_handle.await {
        error!(
            "{}",
            rust_i18n::t!("error.batch_mode_failed", error = format_error_chain(&err))
        );
    }
    Ok(())
}

async fn run_monitor_mode(
    args: &Args,
    immich_api_provider: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
    start: StartState,
) {
    info!("{}", rust_i18n::t!("main.monitor_mode_activated"));
    log_overwrite_policy(args);
    let monitor_config = MonitorConfig::from_args(args);
    monitor::run(
        immich_api_provider,
        &args.prompt,
        &monitor_config,
        host_manager,
        start,
    )
    .await;
}

fn log_overwrite_policy(args: &Args) {
    match args.effective_overwrite_policy() {
        OverwritePolicy::All => info!("{}", rust_i18n::t!("main.ignore_existing_enabled")),
        OverwritePolicy::MissingAi => info!("{}", rust_i18n::t!("main.missing_ai_enabled")),
        OverwritePolicy::None => {}
    }
}

async fn run_batch_mode(
    args: &Args,
    immich_api_provider: &ApiProvider,
    host_manager: Arc<HostManager>,
    assets: Vec<AssetRef>,
    slots: Option<Arc<Slots>>,
) {
    info!(
        "{}",
        rust_i18n::t!("main.images_to_process", count = assets.len().to_string())
    );
    info!(
        "{}",
        rust_i18n::t!("main.model_name", name = args.model_name)
    );
    info!(
        "{}",
        rust_i18n::t!(
            "main.max_concurrent",
            count = args.max_concurrent.to_string()
        )
    );
    info!(
        "{}",
        rust_i18n::t!("main.timeout", seconds = args.timeout.to_string())
    );
    log_overwrite_policy(args);

    let started = std::time::Instant::now();
    let progress = Arc::new(tokio::sync::Mutex::new(Indicator::new(
        assets.len() as u64,
        &rust_i18n::t!("progress.processing_complete"),
    )));

    let results = process_assets_concurrently_with_slots(
        assets,
        immich_api_provider,
        args,
        progress,
        host_manager,
        slots,
    )
    .await;

    if !args.no_final_output {
        display_results(&results, args.max_concurrent > 1, immich_api_provider);
    }
    if args.immich_notifications {
        notify::send_batch_notifications(&results, immich_api_provider, started.elapsed()).await;
    }
}
