//! Circuit breaker state machine, `Retry-After` parsing, and how `HostManager::analyze_image`
//! behaves against a mock AI host that rate-limits or fails.

use immich_analyze::{
    args::Interface,
    circuit_breaker::{
        Blocked, BreakerConfig, BreakerState, CircuitBreakers, Failure, exponential, jitter,
        parse_retry_after,
    },
    error::AnalysisError,
    host_manager::HostManager,
};
use serde_json::json;
use std::{
    collections::HashSet,
    io::Cursor,
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const HOST: &str = "http://ai.example.com:11434";

const fn threshold(count: u32) -> NonZeroU32 {
    NonZeroU32::new(count).expect("a positive threshold")
}

fn breakers(failure_threshold: u32, base_cooldown: Duration) -> CircuitBreakers {
    CircuitBreakers::new(BreakerConfig {
        failure_threshold: threshold(failure_threshold),
        base_cooldown,
        max_cooldown: Duration::from_mins(10),
        rate_limit_backoff: Duration::from_millis(50),
    })
}

// --- Backoff math ------------------------------------------------------------------------

#[test]
fn exponential_backoff_doubles_and_stops_at_the_cap() {
    let base = Duration::from_secs(5);
    let cap = Duration::from_mins(1);

    assert_eq!(exponential(base, 0, cap), base);
    assert_eq!(exponential(base, 1, cap), base);
    assert_eq!(exponential(base, 2, cap), Duration::from_secs(10));
    assert_eq!(exponential(base, 4, cap), Duration::from_secs(40));
    assert_eq!(exponential(base, 5, cap), cap);
    assert_eq!(exponential(base, u32::MAX, cap), cap);
}

#[test]
fn jitter_stays_within_a_tenth_of_the_base() {
    let base = Duration::from_secs(10);
    for _ in 0_u32..1_000 {
        assert!(jitter(base) <= Duration::from_secs(1));
    }
    assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
}

// --- Retry-After -------------------------------------------------------------------------

#[test]
fn retry_after_accepts_delta_seconds() {
    assert_eq!(
        parse_retry_after(" 120 ", SystemTime::now()),
        Some(Duration::from_mins(2))
    );
}

#[test]
fn retry_after_accepts_an_http_date() {
    // 2015-10-21 07:28:00 GMT
    let now = SystemTime::UNIX_EPOCH + Duration::from_mins(24_090_208);
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:29:30 GMT", now),
        Some(Duration::from_secs(90))
    );
}

#[test]
fn retry_after_dates_in_the_past_mean_no_wait() {
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", SystemTime::now()),
        Some(Duration::ZERO)
    );
}

#[test]
fn unparseable_retry_after_is_ignored() {
    assert_eq!(parse_retry_after("soon", SystemTime::now()), None);
    assert_eq!(parse_retry_after("-5", SystemTime::now()), None);
}

// --- State machine -----------------------------------------------------------------------

#[test]
fn faults_below_the_threshold_keep_the_breaker_closed() {
    let breakers = breakers(3, Duration::from_mins(1));

    for _ in 0_u32..2 {
        breakers
            .try_acquire(HOST)
            .expect("closed")
            .fail(Failure::Fault);
    }

    assert_eq!(breakers.state(HOST), BreakerState::Closed);
}

#[test]
fn reaching_the_threshold_opens_the_breaker() {
    let breakers = breakers(3, Duration::from_mins(1));

    for _ in 0_u32..3 {
        breakers
            .try_acquire(HOST)
            .expect("closed")
            .fail(Failure::Fault);
    }

    assert_eq!(breakers.state(HOST), BreakerState::Open);
    assert!(matches!(breakers.try_acquire(HOST), Err(Blocked::Until(_))));
}

#[test]
fn a_success_resets_the_consecutive_fault_count() {
    let breakers = breakers(2, Duration::from_mins(1));

    breakers
        .try_acquire(HOST)
        .expect("closed")
        .fail(Failure::Fault);
    breakers.try_acquire(HOST).expect("closed").succeed();
    breakers
        .try_acquire(HOST)
        .expect("closed")
        .fail(Failure::Fault);

    assert_eq!(breakers.state(HOST), BreakerState::Closed);
}

#[test]
fn rate_limits_pause_without_counting_toward_a_trip() {
    // Threshold 1 and a long cooldown: a fault would open the breaker for a minute, while a
    // 429 with `Retry-After: 0` only pauses it until now, so the next request is a probe.
    let breakers = breakers(1, Duration::from_mins(1));

    breakers
        .try_acquire(HOST)
        .expect("closed")
        .fail(Failure::RateLimited {
            retry_after: Some(Duration::ZERO),
        });

    assert_eq!(breakers.state(HOST), BreakerState::HalfOpen);
    let probe = breakers.try_acquire(HOST).expect("pause is over");
    assert!(probe.is_probe());
}

#[test]
fn retry_after_values_are_capped_at_the_maximum_cooldown() {
    let breakers = CircuitBreakers::new(BreakerConfig {
        max_cooldown: Duration::from_millis(20),
        ..BreakerConfig::default()
    });

    breakers
        .try_acquire(HOST)
        .expect("closed")
        .fail(Failure::RateLimited {
            retry_after: Some(Duration::from_hours(1)),
        });
    std::thread::sleep(Duration::from_millis(40));

    assert_eq!(breakers.state(HOST), BreakerState::HalfOpen);
}

#[test]
fn half_open_admits_exactly_one_probe() {
    let breakers = breakers(1, Duration::ZERO);
    breakers.trip(HOST);

    let probe = breakers.try_acquire(HOST).expect("cooldown is zero");

    assert!(probe.is_probe());
    assert!(matches!(
        breakers.try_acquire(HOST),
        Err(Blocked::ProbeInFlight)
    ));
    drop(probe);
}

#[test]
fn an_abandoned_probe_frees_the_slot_for_the_next_caller() {
    let breakers = breakers(1, Duration::ZERO);
    breakers.trip(HOST);

    drop(breakers.try_acquire(HOST).expect("cooldown is zero"));

    assert!(
        breakers
            .try_acquire(HOST)
            .expect("slot was freed")
            .is_probe()
    );
}

#[test]
fn a_successful_probe_closes_the_breaker() {
    let breakers = breakers(1, Duration::ZERO);
    breakers.trip(HOST);

    breakers.try_acquire(HOST).expect("probe").succeed();

    assert_eq!(breakers.state(HOST), BreakerState::Closed);
    assert!(!breakers.try_acquire(HOST).expect("closed").is_probe());
}

#[test]
fn a_failed_probe_reopens_with_a_longer_cooldown() {
    let breakers = breakers(1, Duration::from_millis(50));
    breakers.trip(HOST);
    std::thread::sleep(Duration::from_millis(80));

    breakers
        .try_acquire(HOST)
        .expect("probe")
        .fail(Failure::Fault);

    // Second trip: 100 ms (+ jitter), so the breaker is still open after the first cooldown.
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(breakers.state(HOST), BreakerState::Open);
    assert_eq!(breakers.trip_cooldown(2), Duration::from_millis(100));
}

#[test]
fn results_of_requests_admitted_before_a_trip_are_ignored() {
    let breakers = breakers(1, Duration::from_mins(1));
    let first = breakers.try_acquire(HOST).expect("closed");
    let late = breakers.try_acquire(HOST).expect("closed");

    first.fail(Failure::Fault);
    late.succeed();

    assert_eq!(breakers.state(HOST), BreakerState::Open);
}

#[tokio::test]
async fn waiters_wake_as_soon_as_the_probe_succeeds() {
    let breakers = breakers(1, Duration::ZERO);
    breakers.trip(HOST);
    let probe = breakers.try_acquire(HOST).expect("probe");

    let waiter = {
        let shared = breakers.clone();
        tokio::spawn(async move {
            loop {
                let notified = shared.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Ok(lease) = shared.try_acquire(HOST) {
                    return lease.is_probe();
                }
                notified.await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !waiter.is_finished(),
        "waiter must not pass while the probe is in flight"
    );

    probe.succeed();

    let got_probe = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("the waiter is woken")
        .expect("the waiter does not panic");
    assert!(!got_probe, "after a successful probe the breaker is closed");
}

// --- analyze_image against a mock host ----------------------------------------------------

fn png() -> bytes::Bytes {
    let mut png = Vec::new();
    image::RgbImage::new(4, 4)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    png.into()
}

fn ok_response() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "message": { "content": "a cat" } }))
}

fn manager(
    server: &MockServer,
    max_retries: u32,
    failure_threshold: u32,
    base_cooldown: Duration,
) -> HostManager {
    HostManager::new(
        vec![server.uri()],
        Interface::Ollama,
        reqwest::Client::new(),
        "test-model".to_owned(),
        5,
        NonZeroU32::new(max_retries),
        Duration::from_millis(1),
        base_cooldown,
        None,
        0,
    )
    .with_breaker_config(BreakerConfig {
        failure_threshold: threshold(failure_threshold),
        base_cooldown,
        max_cooldown: Duration::from_mins(1),
        rate_limit_backoff: Duration::from_millis(1),
    })
}

async fn chat_requests(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == "/api/chat")
        .count()
}

#[tokio::test]
async fn a_429_retry_after_is_honored_before_the_next_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ok_response())
        .mount(&server)
        .await;
    let host_manager = manager(&server, 3, 1, Duration::from_mins(1));

    let started = Instant::now();
    let result = host_manager
        .analyze_image(png(), "describe", Uuid::from_u128(1))
        .await
        .expect("the retry after the pause succeeds");

    assert_eq!(result.description, "a cat");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "Retry-After was not honored"
    );
    assert_eq!(chat_requests(&server).await, 2);
    assert_eq!(
        host_manager.breaker_state(&server.uri()),
        BreakerState::Closed
    );
}

#[tokio::test]
async fn a_failing_single_host_is_not_retried_until_its_cooldown_ends() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let cooldown = Duration::from_millis(400);
    let host_manager = manager(&server, 2, 1, cooldown);

    let started = Instant::now();
    let error = host_manager
        .analyze_image(png(), "describe", Uuid::from_u128(2))
        .await
        .expect_err("the host never recovers");

    assert!(matches!(error, AnalysisError::HttpError { .. }));
    assert_eq!(chat_requests(&server).await, 2);
    assert!(
        started.elapsed() >= cooldown,
        "the second attempt did not wait for the breaker cooldown"
    );
    assert_eq!(
        host_manager.breaker_state(&server.uri()),
        BreakerState::Open
    );
}

#[tokio::test]
async fn concurrent_assets_share_one_probe_after_an_outage() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(ok_response().set_delay(Duration::from_millis(200)))
        .mount(&server)
        .await;
    let host_manager = Arc::new(manager(&server, 1, 1, Duration::from_millis(200)));
    host_manager.mark_host_unavailable(&server.uri());

    let tasks: Vec<_> = (0..4_u128)
        .map(|index| {
            let shared = Arc::clone(&host_manager);
            tokio::spawn(async move {
                shared
                    .analyze_image(png(), "describe", Uuid::from_u128(index))
                    .await
            })
        })
        .collect();

    // Cooldown ends at ~200 ms; the probe is answered at ~400 ms. Halfway through the probe
    // only that one request may have reached the host.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        chat_requests(&server).await,
        1,
        "only the probe may be in flight"
    );

    for task in tasks {
        task.await
            .expect("task does not panic")
            .expect("every asset succeeds once the probe closes the breaker");
    }
    assert_eq!(chat_requests(&server).await, 4);
}

#[tokio::test]
async fn acquiring_a_paused_host_returns_when_the_cooldown_ends() {
    let server = MockServer::start().await;
    let host_manager = manager(&server, 1, 1, Duration::from_millis(100));
    host_manager.mark_host_unavailable(&server.uri());

    let lease = tokio::time::timeout(
        Duration::from_secs(2),
        host_manager.acquire_host(&HashSet::new()),
    )
    .await
    .expect("acquire returns once the cooldown ends")
    .expect("host is configured")
    .expect("host is offered");

    assert!(lease.is_probe());
}
