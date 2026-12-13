//! On-demand HTTP processing. No library discovery or monitoring is started here.

use crate::{
    args::Args,
    asset_processing::process_assets_concurrently,
    error::AnalysisError,
    health,
    host_manager::HostManager,
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    utils::shutdown_signal,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State as AxumState, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse as _, Response},
    routing::{get, post},
};
use axum_extra::{
    TypedHeader,
    headers::{Authorization, authorization::Bearer},
    typed_header::TypedHeaderRejection,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use subtle::ConstantTimeEq as _;
use tokio::sync::Mutex;
#[cfg(feature = "test")]
use tokio::sync::MutexGuard;
use uuid::Uuid;

pub struct State {
    args: Args,
    provider: Arc<ApiProvider>,
    locale: String,
    hosts: Arc<HostManager>,
    // Only one batch runs at a time, keeping max_concurrent global and preventing
    // overlapping requests from racing to overwrite the same description.
    processing: Mutex<()>,
}

impl State {
    /// Builds the shared state used to serve API requests.
    #[must_use]
    pub fn new(
        args: Args,
        provider: Arc<ApiProvider>,
        locale: String,
        hosts: Arc<HostManager>,
    ) -> Self {
        Self {
            args,
            provider,
            locale,
            hosts,
            processing: Mutex::new(()),
        }
    }

    /// Test-only: holds the batch lock until the returned guard is dropped,
    /// simulating a running batch so backpressure can be observed.
    #[cfg(feature = "test")]
    #[doc(hidden)]
    pub async fn hold_batch(&self) -> MutexGuard<'_, ()> {
        self.processing.lock().await
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeRequest {
    #[serde(default)]
    pub asset_ids: Vec<Uuid>,
    #[serde(default)]
    pub urls: Vec<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum AssetStatus {
    Analyzed,
    Skipped,
    Blocked,
    Error,
}

#[derive(Serialize)]
struct AssetResult {
    asset_id: String,
    status: AssetStatus,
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
    /// Validates the submitted references and converts them into asset IDs.
    ///
    /// # Errors
    /// Returns an error when the request is empty, exceeds `max_assets` references
    /// (0 disables the limit), or contains an invalid Immich asset URL.
    pub fn into_assets(self, max_assets: usize) -> Result<Vec<AssetRef>, ApiError> {
        if max_assets > 0 && self.asset_ids.len().saturating_add(self.urls.len()) > max_assets {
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
#[must_use]
pub fn asset_id_from_url(link: &str) -> Option<Uuid> {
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
    AxumState(state): AxumState<Arc<State>>,
    auth: Result<TypedHeader<Authorization<Bearer>>, TypedHeaderRejection>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let expected = state.args.api_token.as_deref().unwrap_or_default();
    let supplied = auth.as_ref().ok().map(|TypedHeader(header)| header.token());
    let authorized =
        !expected.is_empty() && supplied.is_some_and(|token| token_matches(expected, token));
    if !authorized {
        // Log the reason only: never the supplied or expected token.
        let reason = if expected.is_empty() {
            "no token configured"
        } else if supplied.is_none() {
            match &auth {
                Err(rejection) if rejection.is_missing() => "missing Authorization header",
                _ => "malformed Authorization header",
            }
        } else {
            "token mismatch"
        };
        log::warn!(
            "Rejected {} {}: {reason}",
            request.method(),
            request.uri().path()
        );
        let mut response =
            error(StatusCode::UNAUTHORIZED, "Valid Bearer token required").into_response();
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    next.run(request).await
}

/// Compares tokens in constant time so response timing
/// does not reveal how many leading bytes match.
fn token_matches(expected: &str, supplied: &str) -> bool {
    let (expected_bytes, supplied_bytes) = (expected.as_bytes(), supplied.as_bytes());
    expected_bytes.len() == supplied_bytes.len() && expected_bytes.ct_eq(supplied_bytes).into()
}

async fn analyze(
    AxumState(state): AxumState<Arc<State>>,
    payload: Result<Json<AnalyzeRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(request) =
        payload.map_err(|rejection| error(rejection.status(), &rejection.body_text()))?;
    let assets = request.into_assets(state.args.api_max_assets)?;
    let _guard = state.processing.try_lock().map_err(|_| {
        error(
            StatusCode::TOO_MANY_REQUESTS,
            "Another batch is running; retry later",
        )
    })?;
    let progress = Arc::new(Mutex::new(Indicator::new(
        assets.len() as u64,
        &rust_i18n::t!("progress.api_analysis_complete"),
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
            status: AssetStatus::Analyzed,
            description: Some(analysis.description),
            error: None,
        },
        Err(err) => AssetResult {
            asset_id,
            status: match &err {
                AnalysisError::AlreadyProcessed { .. } => AssetStatus::Skipped,
                AnalysisError::PermanentlyRejected { .. } => AssetStatus::Blocked,
                _ => AssetStatus::Error,
            },
            description: None,
            error: Some(err.user_message()),
        },
    })
    .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({"results": results})))
}

pub fn router(state: Arc<State>) -> Router {
    let body_limit = if state.args.api_max_body_size == 0 {
        DefaultBodyLimit::disable()
    } else {
        DefaultBodyLimit::max(state.args.api_max_body_size)
    };
    Router::new()
        .route("/analyze", post(analyze))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorize,
        ))
        .route("/health", get(|| async { "OK" }))
        .layer(body_limit)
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
    health::mark_api_ready();
    let state = Arc::new(State::new(args, provider, locale, hosts));
    let result = axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await;
    if result.is_err() {
        health::mark_api_not_ready();
    }
    result
}
