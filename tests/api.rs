//! Tests for [`immich_analyze::api`]: request validation, bearer-token authorization,
//! backpressure and the end-to-end analyze flow against a mock Immich server.

use axum::{
    Json, Router,
    body::Body,
    extract::Path,
    http::{Request, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use clap::Parser as _;
use immich_analyze::{
    api::{AnalyzeRequest, State, asset_id_from_url, router},
    args::Args,
    host_manager::HostManager,
    immich_api::ApiProvider,
    runner::Runner,
};
use std::{num::NonZeroU32, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tower::ServiceExt as _;
use uuid::Uuid;

const ID: &str = "550e8400-e29b-41d4-a716-446655440000";

fn state(base: &str, extra_args: &[&str]) -> Arc<State> {
    let mut cli = vec![
        "immich-analyze",
        "--api",
        "--api-token",
        "test-token",
        "--max-retries",
        "1",
    ];
    cli.extend(extra_args);
    let args = Args::try_parse_from(cli).expect("test arguments");
    let hosts = Arc::new(HostManager::new(
        vec![base.to_owned()],
        args.interface,
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client"),
        args.model_name.clone(),
        5,
        NonZeroU32::new(1),
        Duration::ZERO,
        Duration::from_secs(1),
        None,
        args.max_image_size,
    ));
    let provider = Arc::new(ApiProvider::new(base, &["immich-key".to_owned()]).expect("provider"));
    let runner = Runner::spawn(args.clone(), provider, hosts);
    Arc::new(State::new(args, runner))
}

async fn submit(app: Router, body: serde_json::Value, token: Option<&str>) -> Response {
    let mut request = Request::post("/analyze").header(header::CONTENT_TYPE, "application/json");
    if let Some(bearer) = token {
        request = request.header(header::AUTHORIZATION, bearer);
    }
    app.oneshot(request.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response")
}

async fn submit_raw(app: Router, body: &str, content_type: Option<&str>) -> Response {
    let mut request = Request::post("/analyze").header(header::AUTHORIZATION, "Bearer test-token");
    if let Some(value) = content_type {
        request = request.header(header::CONTENT_TYPE, value);
    }
    app.oneshot(request.body(Body::from(body.to_owned())).expect("request"))
        .await
        .expect("response")
}

async fn assert_json_error(response: Response) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error response is JSON");
    assert!(
        body.get("error")
            .and_then(serde_json::Value::as_str)
            .is_some(),
        "{status}: {body}"
    );
}

fn test_png() -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut buffer, image::ImageFormat::Png)
        .expect("PNG");
    buffer.into_inner()
}

/// Serves `routes` on an ephemeral port with the shared `/api/chat` stub added,
/// returning the base URL and the server task handle.
async fn spawn_mock_immich(routes: Router) -> (String, tokio::task::JoinHandle<()>) {
    let with_chat = routes.route(
        "/api/chat",
        post(|| async { Json(serde_json::json!({"message": {"content": "A test photograph."}})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        axum::serve(listener, with_chat).await.expect("mock server");
    });
    (base, server)
}

#[test]
fn links_and_ids_are_deduplicated_and_invalid_inputs_rejected() {
    let request: AnalyzeRequest = serde_json::from_value(serde_json::json!({
        "asset_ids": [ID],
        "urls": [format!("https://photos.example.com/albums/other/photos/{ID}?foo=bar")],
    }))
    .expect("request");
    let assets = request.into_assets(100).expect("valid asset references");
    assert_eq!(assets.len(), 1);
    assert_eq!(assets.first().expect("asset").id.to_string(), ID);
    assert!(AnalyzeRequest::default().into_assets(100).is_err());
    assert!(asset_id_from_url("https://example.com/image.jpg").is_none());
    assert!(asset_id_from_url(&format!("file:///photos/{ID}")).is_none());
    assert!(asset_id_from_url("https://example.com/photos/not-a-uuid").is_none());
    assert!(
        serde_json::from_value::<AnalyzeRequest>(serde_json::json!({"asset_ids": ["bad"]}))
            .is_err()
    );
    assert!(serde_json::from_value::<AnalyzeRequest>(serde_json::json!({"assets": [ID]})).is_err());
    assert!(
        AnalyzeRequest {
            asset_ids: vec![Uuid::parse_str(ID).expect("id"); 101],
            urls: vec![],
        }
        .into_assets(100)
        .is_err()
    );
    // 0 disables the asset-count limit.
    assert!(
        AnalyzeRequest {
            asset_ids: vec![Uuid::parse_str(ID).expect("id"); 101],
            urls: vec![],
        }
        .into_assets(0)
        .is_ok()
    );
    assert!(
        AnalyzeRequest {
            asset_ids: vec![Uuid::parse_str(ID).expect("id"), Uuid::nil()],
            urls: vec![],
        }
        .into_assets(1)
        .is_err()
    );
}

#[tokio::test]
async fn zero_body_size_disables_the_body_limit() {
    let body = serde_json::json!({"asset_ids": [ID], "padding": "x".repeat(70 * 1024)});
    let limited = state("http://127.0.0.1:1", &[]);
    let response = submit(
        router(Arc::clone(&limited)),
        body.clone(),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_json_error(response).await;
    let unlimited = state("http://127.0.0.1:1", &["--api-max-body-size", "0"]);
    let response = submit(
        router(Arc::clone(&unlimited)),
        body,
        Some("Bearer test-token"),
    )
    .await;
    // The oversized body passes the disabled limit and is fully read; it is then
    // rejected by JSON deserialization because of the unknown "padding" field.
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_json_error(response).await;
}

#[tokio::test]
async fn extractor_rejections_use_the_json_error_envelope() {
    let app = router(state("http://127.0.0.1:1", &[]));
    let response = submit_raw(app.clone(), "{not json", Some("application/json")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_json_error(response).await;

    let response = submit_raw(app.clone(), r#"{"asset_ids":[]}"#, None).await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_json_error(response).await;

    let response = submit_raw(app, r#"{"assets":[]}"#, Some("application/json")).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_json_error(response).await;
}

#[tokio::test]
async fn authorization_validation_and_health_do_not_contact_immich() {
    // No server listens here: auth, health and validation must all work
    // without making an outbound request.
    let state = state("http://127.0.0.1:1", &[]);
    let app = router(Arc::clone(&state));
    let body = serde_json::json!({"asset_ids": [ID]});
    for token in [
        None,
        Some("Bearer wrong"),
        Some("Bearer"),
        Some("Bearer   "),
        Some("Basic dGVzdA=="),
    ] {
        assert_eq!(
            submit(app.clone(), body.clone(), token).await.status(),
            StatusCode::UNAUTHORIZED,
            "{token:?}"
        );
    }
    let malformed = submit(app.clone(), body.clone(), Some("Basic dGVzdA==")).await;
    assert_eq!(
        malformed
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer")
    );
    assert_json_error(malformed).await;
    assert_eq!(
        submit(
            app.clone(),
            serde_json::json!({}),
            Some("Bearer test-token")
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let health = app
        .clone()
        .oneshot(
            Request::get("/health")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("health");
    assert_eq!(health.status(), StatusCode::OK);
    // Scheme parsing is case-insensitive and allows extra spaces (RFC 9110);
    // reaching the worker proves authorization passed. The worker's Immich call
    // fails against the closed port, which the API reports per asset.
    for auth in [
        "Bearer test-token",
        "bearer test-token",
        "BEARER test-token",
        "Bearer   test-token",
    ] {
        let response = submit(app.clone(), body.clone(), Some(auth)).await;
        assert_eq!(response.status(), StatusCode::OK, "{auth}");
    }
}

#[tokio::test]
async fn full_queue_rejects_requests_with_429() {
    const OTHER_ID: &str = "11111111-1111-4111-8111-111111111111";
    const THIRD_ID: &str = "22222222-2222-4222-8222-222222222222";
    let png = test_png();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let hit = Arc::new(Mutex::new(Some(started_tx)));
    let mock = Router::new().route(
        "/api/assets/{id}/thumbnail",
        get({
            let hit_clone = Arc::clone(&hit);
            move || {
                let hit_handler = Arc::clone(&hit_clone);
                let thumbnail = png.clone();
                async move {
                    let sender = hit_handler.lock().await.take();
                    if let Some(tx) = sender {
                        let _: Result<(), _> = tx.send(());
                    }
                    // Never respond so the single worker stays busy.
                    std::future::pending::<()>().await;
                    thumbnail
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let app = router(state(
        &base,
        &["--queue-capacity", "3", "--max-concurrent", "1"],
    ));

    // One request fills the single in-flight slot and the queue behind it.
    let pending = tokio::spawn(submit(
        app.clone(),
        serde_json::json!({"asset_ids": [ID, OTHER_ID, THIRD_ID]}),
        Some("Bearer test-token"),
    ));
    started_rx.await.expect("worker started");

    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID, OTHER_ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_json_error(response).await;

    pending.abort();
    server.abort();
}

#[tokio::test]
async fn configured_max_assets_limit_is_enforced() {
    let app = router(state("http://127.0.0.1:1", &["--api-max-assets", "1"]));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID, "00000000-0000-0000-0000-000000000000"]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_json_error(response).await;
}

#[tokio::test]
async fn configured_body_size_limit_is_enforced() {
    let app = router(state("http://127.0.0.1:1", &["--api-max-body-size", "10"]));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_json_error(response).await;
}

#[tokio::test]
async fn submitted_asset_is_analyzed_and_written_back_without_library_search() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let writes = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let searches = Arc::new(AtomicUsize::new(0));
    let png = test_png();
    let mock = Router::new()
        .route(
            &format!("/api/assets/{ID}/thumbnail"),
            get(move || {
                let thumbnail = png.clone();
                async move { thumbnail }
            }),
        )
        .route(
            &format!("/api/assets/{ID}"),
            get({
                let metadata_writes = Arc::clone(&writes);
                move || {
                    let history = Arc::clone(&metadata_writes);
                    async move {
                        let saved = history.lock().await;
                        let description = saved
                            .last()
                            .and_then(|body| body.get("description"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let metadata =
                            serde_json::json!({"id": ID, "exifInfo": {"description": description}});
                        drop(saved);
                        Json(metadata)
                    }
                }
            })
            .put({
                let update_writes = Arc::clone(&writes);
                move |Json(body): Json<serde_json::Value>| {
                    let history = Arc::clone(&update_writes);
                    async move {
                        history.lock().await.push(body);
                        StatusCode::OK
                    }
                }
            }),
        )
        .route(
            "/api/assets/00000000-0000-0000-0000-000000000000/thumbnail",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .fallback({
            let unexpected_calls = Arc::clone(&searches);
            move || {
                unexpected_calls.fetch_add(1, Ordering::Relaxed);
                async { StatusCode::NOT_FOUND }
            }
        });
    let (base, server) = spawn_mock_immich(mock).await;
    let app = router(state(&base, &[]));
    let response = submit(
        app.clone(),
        serde_json::json!({
            "asset_ids": [ID], "urls": [format!("https://external.example/photos/{ID}")],
        }),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    assert_eq!(
        body.pointer("/results/0/status"),
        Some(&serde_json::json!("analyzed")),
        "{body}"
    );
    assert_eq!(
        body.pointer("/results/0/asset_id"),
        Some(&serde_json::json!(ID))
    );
    let saved = writes.lock().await;
    assert_eq!(saved.len(), 1);
    assert!(
        saved
            .first()
            .and_then(|item| item.get("description"))
            .and_then(serde_json::Value::as_str)
            .expect("description")
            .contains("A test photograph.")
    );
    drop(saved);
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID, "00000000-0000-0000-0000-000000000000"]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    let results = body
        .get("results")
        .and_then(serde_json::Value::as_array)
        .expect("results");
    assert!(
        results
            .iter()
            .any(|item| item.get("asset_id") == Some(&serde_json::json!(ID))
                && item.get("status") == Some(&serde_json::json!("skipped")))
    );
    assert!(results.iter().any(|item| item.get("asset_id")
        == Some(&serde_json::json!("00000000-0000-0000-0000-000000000000"))
        && item.get("status") == Some(&serde_json::json!("error"))));
    assert_eq!(writes.lock().await.len(), 1);
    assert_eq!(searches.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn wait_for_smart_search_gates_api_analysis_on_queue_status() {
    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let png = test_png();

    let mock = Router::new()
        .route(
            "/api/jobs",
            get({
                let shared = Arc::clone(&events);
                move || {
                    let per_request = Arc::clone(&shared);
                    async move {
                        let mut log = per_request.lock().await;
                        // First poll reports a busy queue, later polls report idle.
                        let busy = !log.contains(&"jobs");
                        log.push("jobs");
                        drop(log);
                        Json(serde_json::json!({
                            "smartSearch": {
                                "jobCounts": {"active": 0_u64, "waiting": u64::from(busy)}
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            &format!("/api/assets/{ID}/thumbnail"),
            get({
                let shared = Arc::clone(&events);
                move || {
                    let per_request = Arc::clone(&shared);
                    let thumbnail = png.clone();
                    async move {
                        per_request.lock().await.push("thumbnail");
                        thumbnail
                    }
                }
            }),
        )
        .route(
            &format!("/api/assets/{ID}"),
            get(|| async { Json(serde_json::json!({"id": ID, "exifInfo": {}})) })
                .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;

    let app = router(state(
        &base,
        &[
            "--wait-for-smart-search",
            "--smart-search-poll-interval",
            "1",
        ],
    ));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    assert_eq!(
        body.pointer("/results/0/status"),
        Some(&serde_json::json!("analyzed")),
        "{body}"
    );

    let recorded = events.lock().await;
    let thumbnail_pos = recorded
        .iter()
        .position(|event| *event == "thumbnail")
        .expect("thumbnail requested");
    assert!(
        recorded
            .iter()
            .take(thumbnail_pos)
            .all(|event| *event == "jobs"),
        "only jobs polls may precede the thumbnail request, events: {recorded:?}"
    );
    assert!(
        thumbnail_pos >= 2,
        "the queue must be polled until idle before analysis proceeds, events: {recorded:?}"
    );
    drop(recorded);
    server.abort();
}

#[tokio::test]
async fn queued_smart_search_waiters_reuse_the_idle_confirmation() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const OTHER_ID: &str = "11111111-1111-4111-8111-111111111111";
    let poll_count = Arc::new(AtomicUsize::new(0));
    let png = test_png();

    let mock = Router::new()
        .route(
            "/api/jobs",
            get({
                let poll_log = Arc::clone(&poll_count);
                move || {
                    let per_request = Arc::clone(&poll_log);
                    async move {
                        // The first poll reports a busy queue, the next one reports idle.
                        let poll = per_request.fetch_add(1, Ordering::Relaxed);
                        Json(serde_json::json!({
                            "smartSearch": {
                                "jobCounts": {"active": 0_u64, "waiting": u64::from(poll == 0)}
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}/thumbnail",
            get(move || {
                let thumbnail = png.clone();
                async move { thumbnail }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let app = router(state(
        &base,
        &[
            "--wait-for-smart-search",
            "--smart-search-poll-interval",
            "1",
            "--max-concurrent",
            "2",
        ],
    ));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID, OTHER_ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    for pointer in ["/results/0/status", "/results/1/status"] {
        assert_eq!(
            body.pointer(pointer),
            Some(&serde_json::json!("analyzed")),
            "{body}"
        );
    }
    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        2,
        "the worker that queued behind the poll must reuse its idle confirmation instead of polling again"
    );
    server.abort();
}

#[tokio::test]
async fn permanent_jobs_failure_disables_the_wait_and_analysis_proceeds() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const OTHER_ID: &str = "11111111-1111-4111-8111-111111111111";
    let poll_count = Arc::new(AtomicUsize::new(0));
    let png = test_png();

    let mock = Router::new()
        .route(
            "/api/jobs",
            get({
                let poll_log = Arc::clone(&poll_count);
                move || {
                    let per_request = Arc::clone(&poll_log);
                    async move {
                        per_request.fetch_add(1, Ordering::Relaxed);
                        StatusCode::FORBIDDEN
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}/thumbnail",
            get(move || {
                let thumbnail = png.clone();
                async move { thumbnail }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let app = router(state(
        &base,
        &[
            "--wait-for-smart-search",
            "--smart-search-poll-interval",
            "1",
            "--max-concurrent",
            "2",
        ],
    ));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID, OTHER_ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    for pointer in ["/results/0/status", "/results/1/status"] {
        assert_eq!(
            body.pointer(pointer),
            Some(&serde_json::json!("analyzed")),
            "{body}"
        );
    }
    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        1,
        "a permanent jobs failure must disable the wait instead of polling again"
    );
    server.abort();
}

#[tokio::test]
async fn transient_jobs_errors_are_retried_until_the_queue_is_idle() {
    use axum::response::IntoResponse as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let poll_count = Arc::new(AtomicUsize::new(0));
    let png = test_png();

    let mock = Router::new()
        .route(
            "/api/jobs",
            get({
                let poll_log = Arc::clone(&poll_count);
                move || {
                    let per_request = Arc::clone(&poll_log);
                    async move {
                        // The first two polls fail transiently, the third reports an idle queue.
                        let poll = per_request.fetch_add(1, Ordering::Relaxed);
                        if poll < 2 {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            Json(serde_json::json!({
                                "smartSearch": {
                                    "jobCounts": {"active": 0_u64, "waiting": 0_u64}
                                }
                            }))
                            .into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}/thumbnail",
            get(move || {
                let thumbnail = png.clone();
                async move { thumbnail }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let app = router(state(
        &base,
        &[
            "--wait-for-smart-search",
            "--smart-search-poll-interval",
            "1",
        ],
    ));
    let response = submit(
        app,
        serde_json::json!({"asset_ids": [ID]}),
        Some("Bearer test-token"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    assert_eq!(
        body.pointer("/results/0/status"),
        Some(&serde_json::json!("analyzed")),
        "{body}"
    );
    assert_eq!(
        poll_count.load(Ordering::Relaxed),
        3,
        "transient jobs failures must be retried until the queue is idle"
    );
    server.abort();
}
