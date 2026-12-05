use bytes::Bytes;
use immich_analyze::{
    args::Interface, circuit_breaker::BreakerState, error::AnalysisError, host_manager::HostManager,
};
use serde_json::json;
use std::{
    collections::HashSet,
    num::NonZeroU32,
    time::{Duration, Instant},
};
use uuid::Uuid;

const HOST_A: &str = "http://a.example.com:11434";
const HOST_B: &str = "http://b.example.com:11434";

fn manager(hosts: &[&str], unavailable_duration: Duration) -> HostManager {
    HostManager::new(
        hosts.iter().map(|host| (*host).to_owned()).collect(),
        Interface::Ollama,
        reqwest::Client::new(),
        "test-model".to_owned(),
        5,
        Some(NonZeroU32::new(1).expect("a positive retry limit")),
        Duration::from_millis(1),
        unavailable_duration,
        None,
        0,
    )
}

#[test]
fn model_lists_are_read_from_the_interface_specific_field() {
    let ollama = json!({"models": [{"name": "qwen3-vl:latest"}, {"name": "llava:7b"}]});
    let openai = json!({"data": [{"id": "vendor/qwen3-vl"}]});

    assert_eq!(
        Interface::Ollama.model_names(&ollama),
        ["qwen3-vl:latest", "llava:7b"]
    );
    assert_eq!(
        Interface::OpenRouter.model_names(&openai),
        ["vendor/qwen3-vl"]
    );
    assert!(Interface::Ollama.model_names(&json!({})).is_empty());
}

#[test]
fn responses_are_read_from_the_interface_specific_field() {
    assert_eq!(
        Interface::Ollama.parse_response(&json!({"message": {"content": " a cat "}})),
        Some(" a cat ")
    );
    assert_eq!(
        Interface::Llamacpp
            .parse_response(&json!({"choices": [{"message": {"content": " a dog "}}]})),
        Some(" a dog ")
    );
}

#[test]
fn unusable_responses_yield_no_content() {
    assert_eq!(Interface::Ollama.parse_response(&json!({})), None);
    assert_eq!(
        Interface::Ollama.parse_response(&json!({"message": {"content": 42_i32}})),
        None
    );
    assert_eq!(
        Interface::Llamacpp.parse_response(&json!({"choices": []})),
        None
    );
    assert_eq!(
        Interface::Llamacpp.parse_response(&json!({"choices": [{"message": {}}]})),
        None
    );
}

#[test]
fn only_openrouter_reports_permanent_content_policy_blocks() {
    let blocked = json!({"error": {"code": 400_i32, "message": "PROHIBITED_CONTENT"}});

    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&blocked)
            .as_deref(),
        Some("PROHIBITED_CONTENT")
    );
    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&json!({"error": "content policy violation"}))
            .as_deref(),
        Some("content policy violation")
    );
    assert_eq!(
        Interface::OpenRouter
            .permanent_rejection_message(&json!({"error": {"message": "  blocked content  "}}))
            .as_deref(),
        Some("blocked content")
    );
    assert!(
        Interface::Ollama
            .permanent_rejection_message(&blocked)
            .is_none()
    );
    assert!(
        Interface::Llamacpp
            .permanent_rejection_message(&blocked)
            .is_none()
    );
}

#[test]
fn transient_and_unrelated_failures_are_not_permanent_blocks() {
    let openrouter = Interface::OpenRouter;

    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": {"message": "rate limit reached"}}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": {"message": "something odd"}}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"message": "prohibited content"}))
            .is_none()
    );
    assert!(
        openrouter
            .permanent_rejection_message(&json!({"error": 42_i32}))
            .is_none()
    );
}

/// Host chosen by a fresh sweep (nothing tried yet), released immediately.
async fn first_choice(host_manager: &HostManager) -> String {
    host_manager
        .acquire_host(&HashSet::new())
        .await
        .expect("a host is configured")
        .expect("a fresh sweep always yields a host")
        .host()
        .to_owned()
}

#[tokio::test]
async fn the_first_configured_host_is_used_while_everything_is_healthy() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_mins(1));

    assert_eq!(first_choice(&host_manager).await, HOST_A);
}

#[tokio::test]
async fn hosts_with_an_open_breaker_are_skipped() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_mins(1));

    host_manager.mark_host_unavailable(HOST_A);

    assert_eq!(host_manager.breaker_state(HOST_A), BreakerState::Open);
    assert_eq!(first_choice(&host_manager).await, HOST_B);
}

#[tokio::test]
async fn a_sweep_tries_each_host_once_and_then_ends() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_mins(1));

    let only_a = HashSet::from([HOST_A.to_owned()]);
    let lease = host_manager
        .acquire_host(&only_a)
        .await
        .expect("hosts are configured")
        .expect("the untried host is offered");
    assert_eq!(lease.host(), HOST_B);
    drop(lease);

    let both = HashSet::from([HOST_A.to_owned(), HOST_B.to_owned()]);
    assert!(
        host_manager
            .acquire_host(&both)
            .await
            .expect("hosts are configured")
            .is_none()
    );
}

#[tokio::test]
async fn a_sweep_ends_instead_of_waiting_when_only_paused_hosts_are_left() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_mins(1));
    host_manager.mark_host_unavailable(HOST_B);

    let only_a = HashSet::from([HOST_A.to_owned()]);
    let started = Instant::now();
    assert!(
        host_manager
            .acquire_host(&only_a)
            .await
            .expect("hosts are configured")
            .is_none()
    );
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_single_open_host_is_waited_for_instead_of_hammered() {
    let cooldown = Duration::from_millis(300);
    let host_manager = manager(&[HOST_A], cooldown);
    host_manager.mark_host_unavailable(HOST_A);

    let started = Instant::now();
    let lease = host_manager
        .acquire_host(&HashSet::new())
        .await
        .expect("the host is configured")
        .expect("the host is offered once its cooldown ends");

    assert!(
        started.elapsed() >= cooldown,
        "returned before the cooldown ended"
    );
    assert!(
        lease.is_probe(),
        "the first request after a cooldown is the probe"
    );
}

#[tokio::test]
async fn a_zero_cooldown_lets_the_probe_through_immediately() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::ZERO);

    host_manager.mark_host_unavailable(HOST_A);

    assert_eq!(first_choice(&host_manager).await, HOST_A);
}

#[tokio::test]
async fn permanently_unavailable_hosts_are_never_selected_again() {
    let host_manager = manager(&[HOST_A], Duration::from_mins(1));

    host_manager.mark_host_unavailable_forever(HOST_A);

    assert!(matches!(
        host_manager.acquire_host(&HashSet::new()).await,
        Err(AnalysisError::AllHostsUnavailable)
    ));
}

#[tokio::test]
async fn permanent_unavailability_outranks_a_paused_host() {
    let host_manager = manager(&[HOST_A, HOST_B], Duration::from_millis(100));

    host_manager.mark_host_unavailable_forever(HOST_A);
    host_manager.mark_host_unavailable(HOST_B);

    assert_eq!(first_choice(&host_manager).await, HOST_B);
}

#[tokio::test]
async fn missing_host_configuration_is_reported_instead_of_requested() {
    let host_manager = manager(&[], Duration::from_mins(1));

    assert!(matches!(
        host_manager.acquire_host(&HashSet::new()).await,
        Err(AnalysisError::AllHostsUnavailable)
    ));
    assert!(matches!(
        host_manager
            .check_model_available_and_mark_unavailable_hosts()
            .await,
        Err(AnalysisError::NoHostsConfigured)
    ));
}

#[tokio::test]
async fn analysis_rejects_undecodable_images_before_contacting_any_host() {
    let host_manager = manager(&[HOST_A], Duration::from_mins(1));

    let error = host_manager
        .analyze_image(
            Bytes::from_static(b"not an image"),
            "describe",
            Uuid::from_u128(1),
        )
        .await
        .expect_err("an undecodable image is rejected during encoding");

    assert!(matches!(error, AnalysisError::ProcessingError { .. }));
}
