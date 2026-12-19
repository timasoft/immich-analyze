//! Tests for [`immich_analyze::runner`]: shared worker concurrency and batch admission.

use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    routing::{get, post},
};
use clap::Parser as _;
use immich_analyze::{
    args::Args,
    error::SubmitError,
    host_manager::HostManager,
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    runner::Runner,
};
use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

const fn asset(id: Uuid) -> AssetRef {
    AssetRef { id }
}

fn spawn_runner(base: &str, extra_args: &[&str]) -> Runner {
    let mut cli = vec!["immich-analyze", "--max-retries", "1"];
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
    Runner::spawn(args, provider, hosts)
}

fn test_png() -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut buffer, image::ImageFormat::Png)
        .expect("PNG");
    buffer.into_inner()
}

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

#[tokio::test]
async fn worker_enforces_max_concurrent_across_submitted_jobs() {
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let third_id = Uuid::from_u128(3);
    let png = test_png();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started_rx) = mpsc::channel(3);
    let (release_tx, release_rx) = watch::channel(false);
    let mock = Router::new()
        .route(
            "/api/assets/{id}/thumbnail",
            get({
                let active_state = Arc::clone(&active);
                let max_seen_state = Arc::clone(&max_active);
                let started_state = started_tx.clone();
                let release_state = release_rx.clone();
                let thumbnail_state = png.clone();
                move |Path(asset_id): Path<Uuid>| {
                    let active_count = Arc::clone(&active_state);
                    let max_seen = Arc::clone(&max_seen_state);
                    let started = started_state.clone();
                    let mut release = release_state.clone();
                    let thumbnail = thumbnail_state.clone();
                    async move {
                        let current = active_count
                            .fetch_add(1, Ordering::SeqCst)
                            .saturating_add(1);
                        max_seen.fetch_max(current, Ordering::SeqCst);
                        let _: Result<(), _> = started.send(asset_id).await;
                        let _: Result<watch::Ref<'_, bool>, tokio::sync::watch::error::RecvError> =
                            release.wait_for(|released| *released).await;
                        active_count.fetch_sub(1, Ordering::SeqCst);
                        thumbnail
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(asset_id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": asset_id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let runner = spawn_runner(&base, &["--max-concurrent", "2"]);
    let batch = tokio::spawn(async move {
        runner
            .analyze_batch(
                vec![asset(first_id), asset(second_id), asset(third_id)],
                Indicator::new(3, "done"),
            )
            .await
    });

    let first_started = started_rx.recv().await.expect("first job started");
    let second_started = started_rx.recv().await.expect("second job started");
    assert_ne!(first_started, second_started);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), started_rx.recv())
            .await
            .is_err(),
        "a third job started while two jobs were still in flight"
    );

    release_tx.send(true).expect("release jobs");
    let results = batch.await.expect("batch task").expect("batch submission");
    assert_eq!(results.len(), 3);
    for (asset_id, result) in &results {
        assert!(matches!(result, Ok(Ok(_))), "{asset_id}");
    }
    let order: Vec<Uuid> = results.iter().map(|(asset_id, _)| *asset_id).collect();
    assert_eq!(
        order,
        [first_id, second_id, third_id],
        "batch results must stay in submission order"
    );
    assert_eq!(max_active.load(Ordering::SeqCst), 2);

    server.abort();
}

#[tokio::test]
async fn try_analyze_batch_rejects_a_batch_that_does_not_fit() {
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let hits = Arc::new(AtomicUsize::new(0));
    let mock = Router::new().route(
        "/api/assets/{id}/thumbnail",
        get({
            let hits_state = Arc::clone(&hits);
            move || {
                let hits_for_call = Arc::clone(&hits_state);
                async move {
                    hits_for_call.fetch_add(1, Ordering::SeqCst);
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }
        }),
    );
    let (base, server) = spawn_mock_immich(mock).await;
    let runner = spawn_runner(&base, &["--queue-capacity", "1", "--max-concurrent", "1"]);

    let result = runner
        .try_analyze_batch(
            vec![asset(first_id), asset(second_id)],
            Indicator::new(2, "done"),
        )
        .await;
    assert!(matches!(result, Err(SubmitError::QueueFull)));

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a rejected batch must not submit any jobs"
    );

    server.abort();
}

#[tokio::test]
async fn batch_waits_for_a_full_queue_and_keeps_results_in_order() {
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let third_id = Uuid::from_u128(3);
    let png = test_png();
    let (started_tx, mut started_rx) = mpsc::channel(3);
    let (release_tx, release_rx) = watch::channel(false);
    let mock = Router::new()
        .route(
            "/api/assets/{id}/thumbnail",
            get({
                let started_state = started_tx.clone();
                let release_state = release_rx.clone();
                let thumbnail_source = png.clone();
                move |Path(asset_id): Path<Uuid>| {
                    let started = started_state.clone();
                    let mut release = release_state.clone();
                    let thumbnail = thumbnail_source.clone();
                    async move {
                        let _: Result<(), _> = started.send(asset_id).await;
                        let _: Result<watch::Ref<'_, bool>, tokio::sync::watch::error::RecvError> =
                            release.wait_for(|released| *released).await;
                        thumbnail
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(asset_id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": asset_id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let runner = spawn_runner(&base, &["--queue-capacity", "1", "--max-concurrent", "1"]);
    let batch = tokio::spawn(async move {
        runner
            .analyze_batch(
                vec![asset(first_id), asset(second_id), asset(third_id)],
                Indicator::new(3, "done"),
            )
            .await
    });

    // The first job is in flight, the second fills the single queue slot and
    // submitting the third has to wait for capacity.
    started_rx.recv().await.expect("first job started");
    tokio::time::sleep(Duration::from_millis(50)).await;

    release_tx.send(true).expect("release jobs");
    let results = batch.await.expect("batch task").expect("batch submission");
    assert_eq!(results.len(), 3);
    for (asset_id, result) in &results {
        assert!(matches!(result, Ok(Ok(_))), "{asset_id}");
    }
    let order: Vec<Uuid> = results.iter().map(|(asset_id, _)| *asset_id).collect();
    assert_eq!(order, [first_id, second_id, third_id]);

    server.abort();
}

#[tokio::test]
async fn cancelling_a_request_releases_the_worker_slot() {
    let cancelled_id = Uuid::from_u128(1);
    let next_id = Uuid::from_u128(2);
    let png = test_png();
    let (started_tx, mut started_rx) = mpsc::channel(1);
    let mock = Router::new()
        .route(
            "/api/assets/{id}/thumbnail",
            get({
                let thumbnail_state = png.clone();
                move |Path(asset_id): Path<Uuid>| {
                    let started = started_tx.clone();
                    let thumbnail = thumbnail_state.clone();
                    async move {
                        if asset_id == cancelled_id {
                            let _: Result<(), _> = started.send(()).await;
                            std::future::pending::<()>().await;
                        }
                        thumbnail
                    }
                }
            }),
        )
        .route(
            "/api/assets/{id}",
            get(|Path(asset_id): Path<Uuid>| async move {
                Json(serde_json::json!({"id": asset_id, "exifInfo": {}}))
            })
            .put(|| async { StatusCode::OK }),
        );
    let (base, server) = spawn_mock_immich(mock).await;
    let runner = spawn_runner(&base, &["--max-concurrent", "1"]);
    let cancelled_runner = runner.clone();
    let cancelled = tokio::spawn(async move { cancelled_runner.analyze(cancelled_id).await });
    started_rx.recv().await.expect("first job started");
    cancelled.abort();
    assert!(cancelled.await.expect_err("cancelled task").is_cancelled());

    let result = tokio::time::timeout(Duration::from_secs(2), runner.analyze(next_id))
        .await
        .expect("worker slot freed after cancellation")
        .expect("submission")
        .expect("analysis");
    assert_eq!(result.asset_id, next_id);

    server.abort();
}
