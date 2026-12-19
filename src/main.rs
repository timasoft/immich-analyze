#![warn(non_ascii_idents)]

use clap::Parser as _;
use immich_analyze::{
    api,
    args::{Args, Modes, OverwritePolicy},
    batch, health,
    host_manager::HostManager,
    immich_api::ApiProvider,
    monitor,
    runner::Runner,
    utils::{
        default_headers, determine_locale, format_error_chain, get_system_locale, validate_args,
    },
};

use std::{num::NonZeroU32, sync::Arc, time::Duration};

rust_i18n::i18n!("locales", fallback = "en");

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logger to enable debug logging
    env_logger::init();

    let system_locale = get_system_locale();
    let available_locales = rust_i18n::available_locales!();
    let args = Args::parse();

    let final_locale = determine_locale(&args.lang, &system_locale, &available_locales);
    rust_i18n::set_locale(&final_locale);
    println!(
        "{}",
        rust_i18n::t!("autodetect.locale_selected", locale = final_locale)
    );

    validate_args(&args)?;

    // Start health check HTTP server for Docker HEALTHCHECK
    let health_port = args.health_port;
    tokio::spawn(async move {
        health::start_health_server(health_port).await;
    });

    // Create data access based on mode
    let immich_api_provider = {
        let api_url = args
            .immich_api_url
            .as_ref()
            .ok_or("IMMICH_API_URL required. Set via --immich-api-url or IMMICH_API_URL env var")?;
        if args.immich_api_keys.is_empty() {
            return Err("IMMICH_API_KEY required. Set via --immich-api-keys or IMMICH_API_KEY env var (comma-separated for multiple keys)".into());
        }
        let provider = ApiProvider::new(api_url, &args.immich_api_keys)?;
        if !args.no_wait_for_immich {
            let timeout_display = if args.wait_timeout == 0 {
                "∞".to_owned()
            } else {
                args.wait_timeout.to_string()
            };
            println!(
                "{}",
                rust_i18n::t!("main.waiting_for_immich", timeout = timeout_display)
            );
            provider
                .wait_until_ready(args.wait_timeout, args.wait_retry_interval)
                .await?;
            println!("{}", rust_i18n::t!("main.immich_ready"));
        }
        println!(
            "{}",
            rust_i18n::t!(
                "main.immich_api_connected",
                api_url = api_url,
                key_count = args.immich_api_keys.len().to_string()
            )
        );
        Arc::new(provider)
    };

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .default_headers(default_headers())
        .build()?;
    let host_manager = Arc::new(HostManager::new(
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
    ));

    if !args.no_preflight_model_check
        && let Err(err) = host_manager
            .check_model_available_and_mark_unavailable_hosts()
            .await
    {
        eprintln!(
            "{}",
            rust_i18n::t!(
                "error.model_preflight_check_failed",
                error = err.user_message()
            )
        );
        std::process::exit(1);
    }

    let modes = args.effective_modes();

    print_run_stats(&args);

    let runner = Runner::spawn(
        args.clone(),
        Arc::clone(&immich_api_provider),
        Arc::clone(&host_manager),
    );

    let all_modes_succeeded = run_modes(args, immich_api_provider, runner, modes).await;

    if !all_modes_succeeded {
        std::process::exit(1);
    }

    Ok(())
}

fn print_run_stats(args: &Args) {
    println!(
        "{}",
        rust_i18n::t!("main.model_name", name = args.model_name)
    );
    println!(
        "{}",
        rust_i18n::t!(
            "main.max_concurrent",
            count = args.max_concurrent.to_string()
        )
    );
    println!(
        "{}",
        rust_i18n::t!("main.timeout", seconds = args.timeout.to_string())
    );
    match args.effective_overwrite_policy() {
        OverwritePolicy::All => println!("{}", rust_i18n::t!("main.ignore_existing_enabled")),
        OverwritePolicy::MissingAi => println!("{}", rust_i18n::t!("main.missing_ai_enabled")),
        OverwritePolicy::None => {}
    }
    if args.wait_for_smart_search {
        println!("{}", rust_i18n::t!("main.wait_for_smart_search"));
    }
}

async fn run_modes(
    args: Args,
    immich_api_provider: Arc<ApiProvider>,
    runner: Runner,
    modes: Modes,
) -> bool {
    let batch_fut = async {
        if modes.batch
            && let Err(err) = batch::run(&args, &immich_api_provider, runner.clone()).await
        {
            eprintln!(
                "{}",
                rust_i18n::t!(
                    "error.batch_mode_failed",
                    error = format_error_chain(err.as_ref())
                )
            );
            false
        } else {
            true
        }
    };

    let monitor_fut = async {
        if modes.monitor {
            run_monitor_mode(&args, Arc::clone(&immich_api_provider), runner.clone()).await;
        }
    };

    let api_fut = async {
        if modes.api
            && let Err(err) = api::run(args.clone(), runner.clone()).await
        {
            eprintln!(
                "{}",
                rust_i18n::t!("error.api_mode_failed", error = format_error_chain(&err))
            );
            false
        } else {
            true
        }
    };

    let (batch_ok, (), api_ok) = tokio::join!(batch_fut, monitor_fut, api_fut);
    batch_ok && api_ok
}

async fn run_monitor_mode(args: &Args, immich_api_provider: Arc<ApiProvider>, runner: Runner) {
    println!("{}", rust_i18n::t!("main.monitor_mode_activated"));
    monitor::run(immich_api_provider, args.api_poll_interval, runner).await;
}
