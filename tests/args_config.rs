use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface, OverwritePolicy, ThumbnailSize},
    config::MonitorConfig,
    utils::validate_args,
};

fn parse(extra: &[&str]) -> Args {
    try_parse(extra).expect("arguments parse successfully")
}

fn try_parse(extra: &[&str]) -> Result<Args, clap::Error> {
    let mut argv = vec!["immich-analyze"];
    argv.extend_from_slice(extra);
    Args::try_parse_from(argv)
}

#[test]
fn explicit_values_override_defaults() {
    let args = parse(&[
        "--monitor",
        "--overwrite-existing",
        "--preserve-human",
        "--enrich-prompt",
        "--interface",
        "llamacpp",
        "--thumbnail-size",
        "thumbnail",
        "--api-poll-interval",
        "42",
        "--max-concurrent",
        "8",
        "--max-image-size",
        "1024",
        "--max-retries",
        "3",
        "--model-name",
        "custom-model",
        "--lang",
        "ru",
    ]);

    assert!(args.monitor);
    assert!(args.overwrite_existing);
    assert!(args.preserve_human);
    assert!(args.enrich_prompt);
    assert_eq!(args.interface, Interface::Llamacpp);
    assert_eq!(args.thumbnail_size, ThumbnailSize::Thumbnail);
    assert_eq!(args.api_poll_interval, 42);
    assert_eq!(args.max_concurrent, 8);
    assert_eq!(args.max_image_size, 1024);
    assert_eq!(args.max_retries, 3);
    assert_eq!(args.model_name, "custom-model");
    assert_eq!(args.lang, "ru");
}

#[test]
fn overwrite_policy_takes_precedence_over_the_legacy_flag() {
    assert_eq!(
        parse(&["--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::All
    );
    assert_eq!(
        parse(&["-O", "missing-ai"]).effective_overwrite_policy(),
        OverwritePolicy::MissingAi
    );
    assert_eq!(
        parse(&["-O", "none", "--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::None
    );
}

#[test]
fn comma_separated_values_are_split() {
    let args = parse(&["--hosts", "http://a.example.com,http://b.example.com"]);

    assert_eq!(args.hosts, ["http://a.example.com", "http://b.example.com"]);

    let keys = parse(&["--immich-api-keys", "key-one,key-two"]).immich_api_keys;
    assert!(keys.contains(&"key-one".to_owned()));
    assert!(keys.contains(&"key-two".to_owned()));
}

#[test]
fn openrouter_defaults_to_their_own_host() {
    let args = parse(&["--interface", "openrouter"]);

    assert_eq!(args.interface, Interface::OpenRouter);
    assert_eq!(args.hosts, ["https://openrouter.ai/api"]);
}

#[test]
fn mutually_exclusive_flags_are_rejected() {
    assert!(try_parse(&["--preserve-human", "--disable-ai-wrapper"]).is_err());
}

#[test]
fn mode_flags_are_independent_and_combinable() {
    let args = parse(&["--api", "--api-token", "test-token", "--batch", "--monitor"]);
    assert!(args.api);
    assert!(args.batch);
    assert!(args.monitor);
    assert!(validate_args(&args).is_ok());
}

#[test]
fn combined_conflicts_with_batch_and_monitor() {
    assert!(try_parse(&["--combined"]).is_ok());
    assert!(try_parse(&["--combined", "--batch"]).is_err());
    assert!(try_parse(&["--combined", "--monitor"]).is_err());
}

#[test]
fn effective_modes_resolve_the_default_and_combined_alias() {
    let default = parse(&[]).effective_modes();
    assert!(default.batch);
    assert!(!default.monitor);
    assert!(!default.api);

    let monitor = parse(&["--monitor"]).effective_modes();
    assert!(!monitor.batch);
    assert!(monitor.monitor);
    assert!(!monitor.api);

    let api = parse(&["--api", "--api-token", "test-token"]).effective_modes();
    assert!(!api.batch);
    assert!(!api.monitor);
    assert!(api.api);

    let api_with_monitor =
        parse(&["--api", "--api-token", "test-token", "--monitor"]).effective_modes();
    assert!(!api_with_monitor.batch);
    assert!(api_with_monitor.monitor);
    assert!(api_with_monitor.api);

    let combined = parse(&["--combined"]).effective_modes();
    assert!(combined.batch);
    assert!(combined.monitor);
    assert!(!combined.api);

    let all =
        parse(&["--api", "--api-token", "test-token", "--batch", "--monitor"]).effective_modes();
    assert!(all.batch);
    assert!(all.monitor);
    assert!(all.api);
}

#[test]
fn api_mode_requires_a_token_and_nonzero_concurrency() {
    assert!(validate_args(&parse(&["--api", "--api-token", ""])).is_err());
    assert!(
        validate_args(&parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--max-concurrent",
            "0",
        ]))
        .is_err()
    );
    assert!(validate_args(&parse(&["--api", "--api-token", "test-token"])).is_ok());
    assert!(try_parse(&["--api-bind", "not-an-address"]).is_err());
}

#[test]
fn smart_search_poll_interval_defaults_to_60_and_is_overridable() {
    assert_eq!(parse(&[]).smart_search_poll_interval, 60);
    assert_eq!(
        parse(&["--smart-search-poll-interval", "15"]).smart_search_poll_interval,
        15
    );
    assert!(try_parse(&["--smart-search-poll-interval", "not-a-number"]).is_err());
}

#[test]
fn smart_search_progress_log_interval_defaults_to_300_and_is_overridable() {
    assert_eq!(parse(&[]).smart_search_progress_log_interval, 300);
    assert_eq!(
        parse(&["--smart-search-progress-log-interval", "30"]).smart_search_progress_log_interval,
        30
    );
    assert!(try_parse(&["--smart-search-progress-log-interval", "soon"]).is_err());
}

#[test]
fn api_max_assets_defaults_to_100_and_is_overridable() {
    assert_eq!(parse(&[]).api_max_assets, 100);
    assert_eq!(
        parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--api-max-assets",
            "5"
        ])
        .api_max_assets,
        5
    );
    assert!(try_parse(&["--api-max-assets", "not-a-number"]).is_err());
}

#[test]
fn api_max_body_size_defaults_to_64_kib_and_is_overridable() {
    assert_eq!(parse(&[]).api_max_body_size, 64 * 1024);
    assert_eq!(
        parse(&[
            "--api",
            "--api-token",
            "test-token",
            "--api-max-body-size",
            "128"
        ])
        .api_max_body_size,
        128
    );
    assert!(try_parse(&["--api-max-body-size", "not-a-number"]).is_err());
}

#[test]
fn unknown_enum_values_are_rejected() {
    assert!(try_parse(&["--interface", "not-an-interface"]).is_err());
    assert!(try_parse(&["--overwrite-policy", "sometimes"]).is_err());
}

#[test]
fn validation_accepts_batch_and_monitor_together() {
    assert!(validate_args(&parse(&["--batch", "--monitor"])).is_ok());
}

#[test]
fn monitor_config_is_derived_from_args() {
    let args = parse(&[
        "--monitor",
        "--enrich-prompt",
        "--preserve-human",
        "--thumbnail-size",
        "fullsize",
        "--api-poll-interval",
        "7",
        "--wait-for-smart-search",
        "--smart-search-poll-interval",
        "15",
        "--smart-search-progress-log-interval",
        "30",
        "-O",
        "all",
    ]);

    let config = MonitorConfig::from_args(&args, "ru");

    assert_eq!(config.lang, "ru");
    assert_eq!(config.overwrite_policy, OverwritePolicy::All);
    assert_eq!(config.api_poll_interval, 7);
    assert!(config.enrich_prompt);
    assert!(config.preserve_human);
    assert!(!config.disable_ai_wrapper);
    assert_eq!(config.thumbnail_size, ThumbnailSize::Fullsize);
    assert!(config.wait_for_smart_search);
    assert_eq!(config.smart_search_poll_interval, 15);
    assert_eq!(config.smart_search_progress_log_interval, 30);
}

#[test]
fn monitor_config_keeps_the_disabled_ai_wrapper_flag() {
    let args = parse(&["--monitor", "--disable-ai-wrapper"]);

    let config = MonitorConfig::from_args(&args, "en");

    assert!(config.disable_ai_wrapper);
    assert!(!config.preserve_human);
}
