//! On-demand HTTP processing. No library discovery or monitoring is started here.

use crate::{
    args::Args,
    asset_processing::process_assets_concurrently,
    error::AnalysisError,
    host_manager::HostManager,
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    utils::shutdown_signal,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse as _, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

struct ApiState {
    args: Args,
    provider: Arc<ApiProvider>,
    locale: String,
    hosts: Arc<HostManager>,
    // Only one batch runs at a time, keeping max_concurrent global and preventing
    // overlapping requests from racing to overwrite the same description.
    processing: Mutex<()>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeRequest {
    #[serde(default)]
    asset_ids: Vec<Uuid>,
    #[serde(default)]
    urls: Vec<String>,
}

#[derive(Serialize)]
struct AssetResult {
    asset_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn error(status: StatusCode, message: &str) -> ApiError {
    (status, Json(serde_json::json!({"error": message})))
}

impl AnalyzeRequest {
    fn into_assets(self, max_assets: usize) -> Result<Vec<AssetRef>, ApiError> {
        if self.asset_ids.len().saturating_add(self.urls.len()) > max_assets {
            return Err(error(
                StatusCode::BAD_REQUEST,
                &format!("Submit at most {max_assets} assets"),
            ));
        }
        let mut ids = self.asset_ids;
        for link in self.urls {
            let id = asset_id_from_url(&link)
                .ok_or_else(|| error(StatusCode::BAD_REQUEST, "Invalid Immich asset URL"))?;
            ids.push(id);
        }
        if ids.is_empty() {
            return Err(error(StatusCode::BAD_REQUEST, "Submit asset_ids or urls"));
        }
        let mut seen = HashSet::new();
        Ok(ids
            .into_iter()
            .filter(|id| seen.insert(*id))
            .map(|id| AssetRef { id })
            .collect())
    }
}

// Links are only parsed for IDs. Their hosts are never contacted: all image and
// metadata requests go to the configured Immich server using its existing keys.
fn asset_id_from_url(link: &str) -> Option<Uuid> {
    let url = url::Url::parse(link).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    segments.windows(2).rev().find_map(|pair| match pair {
        ["photos" | "assets", id] => Uuid::parse_str(id).ok(),
        _ => None,
    })
}

async fn authorize(
    State(state): State<Arc<ApiState>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let expected = state.args.api_token.as_deref().unwrap_or_default();
    let supplied = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if expected.is_empty() || supplied != Some(expected) {
        return error(StatusCode::UNAUTHORIZED, "Valid Bearer token required").into_response();
    }
    next.run(request).await
}

async fn analyze(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<AnalyzeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let assets = request.into_assets(state.args.api_max_assets)?;
    let _guard = state.processing.try_lock().map_err(|_| {
        error(
            StatusCode::TOO_MANY_REQUESTS,
            "Another batch is running; retry later",
        )
    })?;
    let progress = Arc::new(Mutex::new(Indicator::new(
        assets.len() as u64,
        "API analysis",
    )));
    let results = process_assets_concurrently(
        assets,
        &state.provider,
        &state.args,
        &state.locale,
        progress,
        Arc::clone(&state.hosts),
    )
    .await
    .into_iter()
    .map(|(asset_id, result)| match result {
        Ok(analysis) => AssetResult {
            asset_id,
            status: "analyzed",
            description: Some(analysis.description),
            error: None,
        },
        Err(err) => AssetResult {
            asset_id,
            status: match &err {
                AnalysisError::AlreadyProcessed { .. } => "skipped",
                AnalysisError::PermanentlyRejected { .. } => "blocked",
                _ => "error",
            },
            description: None,
            error: Some(err.user_message()),
        },
    })
    .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({"results": results})))
}

fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/analyze", post(analyze))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorize,
        ))
        .route("/health", get(|| async { "OK" }))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

/// Serve on-demand requests until interrupted, without discovering library assets.
///
/// # Errors
/// Returns an error if the HTTP listener cannot be bound or served.
pub async fn run(
    args: Args,
    provider: Arc<ApiProvider>,
    locale: String,
    hosts: Arc<HostManager>,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(args.api_bind).await?;
    log::info!("API server listening on {}", listener.local_addr()?);
    let state = Arc::new(ApiState {
        args,
        provider,
        locale,
        hosts,
        processing: Mutex::new(()),
    });
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use clap::Parser as _;
    use std::{num::NonZeroU32, time::Duration};
    use tower::ServiceExt as _;

    const ID: &str = "550e8400-e29b-41d4-a716-446655440000";

    fn state(base: &str, extra_args: &[&str]) -> Arc<ApiState> {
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
        Arc::new(ApiState {
            args,
            provider: Arc::new(
                ApiProvider::new(base, &["immich-key".to_owned()]).expect("provider"),
            ),
            locale: "en".to_owned(),
            hosts,
            processing: Mutex::new(()),
        })
    }

    async fn submit(app: Router, body: serde_json::Value, token: Option<&str>) -> Response {
        let mut request =
            Request::post("/analyze").header(header::CONTENT_TYPE, "application/json");
        if let Some(bearer) = token {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        app.oneshot(request.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response")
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
        assert!(
            serde_json::from_value::<AnalyzeRequest>(serde_json::json!({"assets": [ID]})).is_err()
        );
        assert!(
            AnalyzeRequest {
                asset_ids: vec![Uuid::parse_str(ID).expect("id"); 101],
                urls: vec![],
            }
            .into_assets(100)
            .is_err()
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
    async fn authorization_validation_and_busy_batches_do_not_contact_immich() {
        // No server listens here: auth, health, validation and backpressure must
        // all work without making an outbound request.
        let state = state("http://127.0.0.1:1", &[]);
        let app = router(Arc::clone(&state));
        let body = serde_json::json!({"asset_ids": [ID]});
        for token in [None, Some("Bearer wrong")] {
            assert_eq!(
                submit(app.clone(), body.clone(), token).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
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
        let _guard = state.processing.lock().await;
        assert_eq!(
            submit(app, body, Some("Bearer test-token")).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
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
    }

    #[tokio::test]
    async fn submitted_asset_is_analyzed_and_written_back_without_library_search() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let writes = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let searches = Arc::new(AtomicUsize::new(0));
        let mut png_buffer = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png_buffer, image::ImageFormat::Png)
            .expect("PNG");
        let png = png_buffer.into_inner();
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
                            let description = saved.last().and_then(|body| body.get("description")).and_then(serde_json::Value::as_str).unwrap_or_default();
                            let metadata = serde_json::json!({"id": ID, "exifInfo": {"description": description}});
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
                "/api/chat",
                post(|| async {
                    Json(serde_json::json!({"message": {"content": "A test photograph."}}))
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, mock).await.expect("mock server");
        });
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
}
