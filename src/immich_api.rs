use crate::{
    args::ThumbnailSize,
    error::{AnalysisError, Subject},
    health::{mark_activity, sleep_with_activity},
    utils::{default_headers, format_error_chain},
};
use bytes::Bytes;
use log::{debug, error, info, warn};
use reqwest::{Client, StatusCode, header::HeaderValue};
use serde::Deserialize;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

/// Reference to an asset with minimal metadata needed for processing.
#[derive(Debug, Clone)]
pub struct AssetRef {
    /// Unique identifier of the asset (UUID)
    pub id: Uuid,
}

/// Internal response structure for asset metadata.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetResponse {
    pub id: String,
    #[serde(default)]
    pub exif_info: Option<ExifInfo>,
    #[serde(default)]
    pub thumbhash: Option<String>,
}

/// Person info from Immich API (subset of `PersonWithFacesResponseDto`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonInfo {
    pub name: String,
    #[serde(default)]
    pub birth_date: Option<String>,
}

/// Tag info from Immich API (subset of `TagResponseDto`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagInfo {
    pub value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExifInfo {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub make: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub date_time_original: Option<String>,
    #[serde(default)]
    pub lens_model: Option<String>,
    #[serde(default)]
    pub exposure_time: Option<String>,
    #[serde(default)]
    pub f_number: Option<f64>,
    #[serde(default)]
    pub focal_length: Option<f64>,
    #[serde(default)]
    pub iso: Option<u32>,
    #[serde(default)]
    pub rating: Option<i8>,
    #[serde(default)]
    pub time_zone: Option<String>,
}

/// Response wrapper for full asset metadata including file creation date and EXIF info.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetMetadata {
    #[serde(default)]
    pub original_file_name: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub file_created_at: Option<String>,
    #[serde(default)]
    pub local_date_time: Option<String>,
    #[serde(default)]
    pub height: Option<i32>,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub original_mime_type: Option<String>,
    #[serde(default)]
    pub people: Vec<PersonInfo>,
    #[serde(default)]
    pub tags: Vec<TagInfo>,
    #[serde(default)]
    pub exif_info: Option<ExifInfo>,
}

/// Response wrapper for paginated search results.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetSearchResponse {
    assets: AssetSearchResult,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetSearchResult {
    items: Vec<AssetResponse>,
    #[serde(default)]
    next_page: Option<String>,
}

/// Response of `GET /api/jobs`; only the Smart Search queue is read.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobsStatus {
    pub smart_search: JobQueueStatus,
}

/// Status of one Immich job queue.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobQueueStatus {
    pub job_counts: JobCounts,
}

/// Number of jobs in each state for one queue.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCounts {
    #[serde(default)]
    pub active: u64,
    #[serde(default)]
    pub waiting: u64,
}

/// Provider for accessing Immich data via the REST API.
/// Supports multiple API keys for multi-user setups.
#[derive(Clone)]
pub struct ApiProvider {
    /// HTTP clients with authentication headers (one per API key)
    clients: Vec<Client>,
    /// Base URL of the Immich server (e.g., "<https://immich.example.com>")
    base_url: Url,
    /// Serializes Smart Search status polling across concurrent users of this provider
    smart_search_wait: Arc<Mutex<()>>,
    /// Incremented whenever a status poll finds the queue idle
    smart_search_idle_epoch: Arc<AtomicU64>,
    /// Set once a permanent jobs-status failure disables the wait for this run
    smart_search_disabled: Arc<AtomicBool>,
}

impl std::fmt::Debug for ApiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiProvider")
            .field("base_url", &self.base_url)
            .field("clients", &format!("{} clients", self.clients.len()))
            .finish_non_exhaustive()
    }
}

impl ApiProvider {
    const PAGE_SIZE: usize = 1000;

    /// Creates a new Immich API provider.
    ///
    /// # Arguments
    /// * `base_url` - Base URL of the Immich server
    /// * `api_keys` - List of API keys for authentication (created in Immich web UI)
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when `base_url_str` is not a valid URL or `api_keys` is empty,
    /// [`AnalysisError::InvalidApiKey`] when a key contains characters that are invalid in an HTTP header,
    /// and [`AnalysisError::HttpClientError`] when the HTTP client cannot be built.
    pub fn new(base_url_str: &str, api_keys: &[String]) -> Result<Self, AnalysisError> {
        let base_url = Url::parse(base_url_str).map_err(|err| AnalysisError::InvalidConfig {
            error: format_error_chain(&err),
        })?;

        let clients: Vec<Client> = api_keys
            .iter()
            .map(|api_key| {
                let mut headers = default_headers();
                let header_value =
                    HeaderValue::from_str(api_key).map_err(|_| AnalysisError::InvalidApiKey)?;
                headers.insert("x-api-key", header_value);

                Client::builder()
                    .default_headers(headers)
                    .timeout(Duration::from_secs(30))
                    .build()
                    .map_err(|err| AnalysisError::HttpClientError {
                        asset_id: None,
                        error: format_error_chain(&err),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;

        if clients.is_empty() {
            return Err(AnalysisError::InvalidConfig {
                error: "At least one API key is required".to_owned(),
            });
        }

        Ok(Self {
            clients,
            base_url,
            smart_search_wait: Arc::new(Mutex::new(())),
            smart_search_idle_epoch: Arc::new(AtomicU64::new(0)),
            smart_search_disabled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Waits for the Immich server to become reachable by pinging `/api/server/ping`.
    ///
    /// Retries until the server responds with `"pong"` or the timeout is exceeded.
    ///
    /// # Arguments
    /// * `timeout_secs` — maximum time to wait in seconds (0 = no limit)
    /// * `retry_interval` — seconds between retries
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the ping URL cannot be built,
    /// and [`AnalysisError::HttpClientError`] when the timeout is exceeded before the
    /// server answers with `"pong"`.
    pub async fn wait_until_ready(
        &self,
        timeout_secs: u64,
        retry_interval: u64,
    ) -> Result<(), AnalysisError> {
        let ping_url =
            self.base_url
                .join("/api/server/ping")
                .map_err(|err| AnalysisError::InvalidConfig {
                    error: format_error_chain(&err),
                })?;

        let deadline = if timeout_secs == 0 {
            None
        } else {
            Some(
                Instant::now()
                    .checked_add(Duration::from_secs(timeout_secs))
                    .unwrap_or_else(Instant::now),
            )
        };
        let mut attempt: u64 = 0;

        loop {
            attempt = attempt.saturating_add(1);
            let mut last_err = String::new();
            let mut success = false;

            for client in &self.clients {
                let response = client.get(ping_url.clone()).send().await;
                match response {
                    Ok(resp) if resp.status().is_success() => {
                        let body = resp.text().await.unwrap_or_default();
                        if body.contains("pong") {
                            success = true;
                            break;
                        }
                        last_err = format!("unexpected response: {body}");
                    }
                    Ok(resp) => {
                        last_err = format!("HTTP {}", resp.status());
                    }
                    Err(err) => {
                        last_err = format_error_chain(&err);
                    }
                }
            }

            if success {
                return Ok(());
            }

            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                let timeout_display = if timeout_secs == 0 {
                    "∞".to_owned()
                } else {
                    timeout_secs.to_string()
                };
                return Err(AnalysisError::HttpClientError {
                    asset_id: None,
                    error: format!(
                        "Timed out waiting for Immich after {timeout_display}s: {last_err}"
                    ),
                });
            }

            info!("Attempt {attempt}, retrying in {retry_interval}s (last error: {last_err})");
            tokio::time::sleep(Duration::from_secs(retry_interval)).await;
        }
    }

    /// Reports whether Immich's Smart Search queue is idle (nothing waiting or running).
    ///
    /// Calls `GET /api/jobs` (requires `job.read` permission).
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the jobs URL cannot be built,
    /// [`AnalysisError::HttpError`] or [`AnalysisError::HttpClientError`] when the request fails,
    /// and [`AnalysisError::JsonParsing`] when the response is not a jobs payload.
    pub async fn smart_search_idle(&self) -> Result<bool, AnalysisError> {
        let url = self
            .base_url
            .join("/api/jobs")
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let mut last_error = None;
        for client in &self.clients {
            match client.get(url.clone()).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<JobsStatus>().await {
                    Ok(jobs) => {
                        let counts = jobs.smart_search.job_counts;
                        return Ok(counts.waiting == 0 && counts.active == 0);
                    }
                    Err(err) => {
                        last_error = Some(AnalysisError::JsonParsing {
                            subject: Subject::Jobs,
                            error: format_error_chain(&err),
                        });
                    }
                },
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::Jobs,
                        response: resp.text().await.unwrap_or_default(),
                    });
                }
                Err(err) => {
                    last_error = Some(AnalysisError::HttpClientError {
                        asset_id: None,
                        error: format_error_chain(&err),
                    });
                }
            }
        }

        Err(
            last_error.unwrap_or_else(|| AnalysisError::HttpClientError {
                asset_id: None,
                error: "No API keys available".to_owned(),
            }),
        )
    }

    /// Blocks until Immich's Smart Search queue is idle.
    ///
    /// Keeps reporting health while it waits, so a long wait is not mistaken for a hung process.
    /// Emits a progress log with the elapsed time every `progress_log_interval_secs` seconds;
    /// `0` disables progress logging.
    ///
    /// Waiters sharing this provider queue behind one another: the first one polls the queue, and
    /// a waiter that queued up in the meantime reuses an idle confirmation made while it waited.
    ///
    /// A permanent failure (for example a missing `job.read` permission) disables the wait for the
    /// rest of the run instead of blocking analysis forever.
    pub async fn wait_for_smart_search_idle(
        &self,
        poll_interval_secs: u64,
        progress_log_interval_secs: u64,
    ) {
        let epoch = self.smart_search_idle_epoch.load(Ordering::Acquire);
        let _wait_guard = self.smart_search_wait.lock().await;
        if self.smart_search_disabled.load(Ordering::Relaxed) {
            return;
        }
        if self.smart_search_idle_epoch.load(Ordering::Acquire) != epoch {
            // Another waiter confirmed the queue was idle while this call was queued.
            return;
        }
        let progress_log_interval = Duration::from_secs(progress_log_interval_secs);
        let started = Instant::now();
        let mut last_progress_log = Duration::ZERO;
        let mut saw_busy = false;
        loop {
            match self.smart_search_idle().await {
                Ok(true) => {
                    self.smart_search_idle_epoch.fetch_add(1, Ordering::Release);
                    if saw_busy {
                        info!(
                            "Immich Smart Search is idle after {}s; resuming analysis",
                            started.elapsed().as_secs()
                        );
                    }
                    return;
                }
                Ok(false) => {
                    saw_busy = true;
                    debug!("Immich Smart Search is busy; pausing analysis");
                }
                Err(err) if err.is_retryable() => warn!(
                    "Could not read Immich Smart Search status: {}",
                    err.user_message()
                ),
                Err(err) => {
                    error!(
                        "Cannot read Immich Smart Search status ({}); continuing without waiting",
                        err.user_message()
                    );
                    self.smart_search_disabled.store(true, Ordering::Relaxed);
                    return;
                }
            }
            mark_activity();
            let waited = started.elapsed();
            if progress_log_interval_secs > 0
                && waited.saturating_sub(last_progress_log) >= progress_log_interval
            {
                info!(
                    "Still waiting for Immich Smart Search to go idle ({}s elapsed)",
                    waited.as_secs()
                );
                last_progress_log = waited;
            }
            sleep_with_activity(Duration::from_secs(poll_interval_secs)).await;
        }
    }

    /// Fetches the analyzable assets from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    /// Assets whose `thumbhash` is missing are skipped.
    /// Fully paginates each API key separately (multi-user support).
    /// Tries all keys for each page request on failure.
    ///
    /// # Returns
    /// `Vec<AssetRef>` containing the IDs of the analyzable assets.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when a page request fails,
    /// [`AnalysisError::HttpError`] when a page request answers with a non-success status,
    /// [`AnalysisError::JsonParsing`] when a page body cannot be parsed,
    /// and [`AnalysisError::InvalidUuid`] when a page carries a malformed asset ID.
    pub async fn get_assets(&self) -> Result<Vec<AssetRef>, AnalysisError> {
        self.search_assets_paginated(None).await
    }

    /// Fetches the analyzable assets created after a specific timestamp from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    /// Uses the `createdAfter` filter to retrieve only assets added to Immich
    /// after the specified date. This is useful for incremental polling in monitor mode.
    /// Assets whose `thumbhash` is missing are skipped.
    /// Fully paginates each API key separately (multi-user support).
    /// Tries all keys for each page request on failure.
    ///
    /// # Arguments
    /// * `since` - ISO 8601 formatted datetime string (e.g., "2024-01-15T10:30:00.000Z")
    ///   representing the cutoff timestamp. Assets created after this time
    ///   will be included in the results.
    ///
    /// # Returns
    /// `Vec<AssetRef>` containing the analyzable assets created after the specified timestamp.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when a page request fails,
    /// [`AnalysisError::HttpError`] when a page request answers with a non-success status,
    /// [`AnalysisError::JsonParsing`] when a page body cannot be parsed,
    /// and [`AnalysisError::InvalidUuid`] when a page carries a malformed asset ID.
    ///
    /// # Example
    /// ```rust
    /// # use immich_analyze::{error::AnalysisError, immich_api::ApiProvider};
    /// # async fn fetch_new_assets(
    /// #     provider: &ApiProvider,
    /// # ) -> Result<Vec<immich_analyze::immich_api::AssetRef>, AnalysisError> {
    /// let since = "2024-01-01T00:00:00.000Z";
    /// let assets = provider.get_assets_since_timestamp(since).await?;
    /// # Ok(assets)
    /// # }
    /// ```
    pub async fn get_assets_since_timestamp(
        &self,
        since: impl Into<String>,
    ) -> Result<Vec<AssetRef>, AnalysisError> {
        self.search_assets_paginated(Some(since.into())).await
    }

    /// Shared paginated search across all clients.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    /// Assets whose `thumbhash` is missing are skipped.
    async fn search_assets_paginated(
        &self,
        since: Option<String>,
    ) -> Result<Vec<AssetRef>, AnalysisError> {
        let mut all_assets = Vec::new();
        let mut skipped = 0_usize;

        let search_url = self.base_url.join("/api/search/metadata").map_err(|err| {
            AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            }
        })?;

        for client in &self.clients {
            let mut page: usize = 1;
            loop {
                let mut body = serde_json::json!({
                    "page": page,
                    "size": Self::PAGE_SIZE,
                    "withExif": true,
                });
                if let Some(since_val) = &since
                    && let Some(obj) = body.as_object_mut()
                {
                    obj.insert(
                        "createdAfter".to_owned(),
                        serde_json::Value::String(since_val.clone()),
                    );
                }

                let response = client
                    .post(search_url.clone())
                    .json(&body)
                    .send()
                    .await
                    .map_err(|err| AnalysisError::HttpClientError {
                        asset_id: None,
                        error: format_error_chain(&err),
                    })?;

                if !response.status().is_success() {
                    let status = response.status();
                    let body = match response.text().await {
                        Ok(text) => text,
                        Err(err) => {
                            warn!("Failed to read error response body: {err}");
                            String::new()
                        }
                    };
                    return Err(AnalysisError::HttpError {
                        status,
                        subject: Subject::AssetsList,
                        response: body,
                    });
                }

                let search_result: AssetSearchResponse =
                    response
                        .json()
                        .await
                        .map_err(|err| AnalysisError::JsonParsing {
                            subject: Subject::AssetsList,
                            error: format_error_chain(&err),
                        })?;

                if search_result.assets.items.is_empty() {
                    break;
                }

                for item in search_result.assets.items {
                    if item.thumbhash.is_none_or(|hash| hash.is_empty()) {
                        skipped = skipped.saturating_add(1);
                        debug!("Skipping asset {} without a generated thumbnail", item.id);
                        continue;
                    }

                    let asset_id =
                        Uuid::parse_str(&item.id).map_err(|_| AnalysisError::InvalidUuid {
                            asset_id: item.id.clone(),
                        })?;

                    all_assets.push(AssetRef { id: asset_id });
                }

                if search_result.assets.next_page.is_none() {
                    break;
                }
                page = page.saturating_add(1);
            }
        }

        if skipped > 0 {
            info!("Skipped {skipped} asset(s) without a generated thumbnail");
        }

        Ok(all_assets)
    }

    /// Gets the raw thumbnail bytes for an asset.
    ///
    /// Calls `GET /api/assets/{id}/thumbnail?size={preview|thumbnail}`
    /// (requires `asset.view` permission).
    /// Downloads the thumbnail into memory and returns its bytes.
    /// Tries all API keys until one succeeds.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    /// * `thumbnail_size` - Thumbnail rendition to fetch
    ///
    /// # Returns
    /// Reference-counted buffer holding the thumbnail image bytes
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the thumbnail URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when the request or the response body transfer fails,
    /// and [`AnalysisError::HttpError`] when the server answers with a non-success status.
    pub async fn get_thumbnail_bytes(
        &self,
        asset_id: &Uuid,
        thumbnail_size: ThumbnailSize,
    ) -> Result<Bytes, AnalysisError> {
        let url = self
            .base_url
            .join(&format!(
                "/api/assets/{asset_id}/thumbnail?size={thumbnail_size}"
            ))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let mut last_error = None;
        for client in &self.clients {
            let response = client.get(url.clone()).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => {
                    let bytes =
                        resp.bytes()
                            .await
                            .map_err(|err| AnalysisError::HttpClientError {
                                asset_id: Some(*asset_id),
                                error: format_error_chain(&err),
                            })?;

                    return Ok(bytes);
                }
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::Asset(*asset_id),
                        response: match resp.text().await {
                            Ok(text) => text,
                            Err(err) => {
                                warn!("Failed to read response body: {err}");
                                String::new()
                            }
                        },
                    });
                }
                Err(err) => {
                    last_error = Some(AnalysisError::HttpClientError {
                        asset_id: Some(*asset_id),
                        error: format_error_chain(&err),
                    });
                }
            }
        }

        Err(
            last_error.unwrap_or_else(|| AnalysisError::HttpClientError {
                asset_id: Some(*asset_id),
                error: "No API keys available".to_owned(),
            }),
        )
    }

    /// Updates the description for an asset.
    ///
    /// Calls `PUT /api/assets/{id}` (requires `asset.update` permission).
    /// Tries all API keys until one succeeds.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    /// * `description` - New description text
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when the request fails,
    /// and [`AnalysisError::HttpError`] when the server answers with a non-success status.
    pub async fn update_description(
        &self,
        asset_id: &Uuid,
        description: &str,
    ) -> Result<(), AnalysisError> {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct UpdateRequest<'a> {
            description: &'a str,
        }

        let url = self
            .base_url
            .join(&format!("/api/assets/{asset_id}"))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let body = UpdateRequest { description };

        let mut last_error = None;
        for client in &self.clients {
            let response = client.put(url.clone()).json(&body).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::Asset(*asset_id),
                        response: match resp.text().await {
                            Ok(text) => text,
                            Err(err) => {
                                warn!("Failed to read response body: {err}");
                                String::new()
                            }
                        },
                    });
                }
                Err(err) => {
                    last_error = Some(AnalysisError::HttpClientError {
                        asset_id: Some(*asset_id),
                        error: format_error_chain(&err),
                    });
                }
            }
        }

        Err(
            last_error.unwrap_or_else(|| AnalysisError::HttpClientError {
                asset_id: Some(*asset_id),
                error: "No API keys available".to_owned(),
            }),
        )
    }

    /// Checks if an asset already has a description via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    /// Tries all API keys until one succeeds.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    ///
    /// # Returns
    /// `true` if description exists and is non-empty, `false` otherwise.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when the request fails,
    /// [`AnalysisError::HttpError`] when the server answers with a non-success status,
    /// and [`AnalysisError::JsonParsing`] when the asset body cannot be parsed.
    pub async fn has_description(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        let url = self
            .base_url
            .join(&format!("/api/assets/{asset_id}"))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let mut last_error = None;
        for client in &self.clients {
            let response = client.get(url.clone()).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => {
                    let asset: AssetResponse =
                        resp.json()
                            .await
                            .map_err(|err| AnalysisError::JsonParsing {
                                subject: Subject::Asset(*asset_id),
                                error: format_error_chain(&err),
                            })?;

                    return Ok(asset
                        .exif_info
                        .as_ref()
                        .and_then(|exif| exif.description.as_ref())
                        .is_some_and(|desc| !desc.is_empty()));
                }
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::Asset(*asset_id),
                        response: match resp.text().await {
                            Ok(text) => text,
                            Err(err) => {
                                warn!("Failed to read response body: {err}");
                                String::new()
                            }
                        },
                    });
                }
                Err(err) => {
                    last_error = Some(AnalysisError::HttpClientError {
                        asset_id: Some(*asset_id),
                        error: format_error_chain(&err),
                    });
                }
            }
        }

        Err(
            last_error.unwrap_or_else(|| AnalysisError::HttpClientError {
                asset_id: Some(*asset_id),
                error: "No API keys available".to_owned(),
            }),
        )
    }

    /// Checks if an asset exists via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    /// Tries all API keys until one succeeds.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    ///
    /// # Returns
    /// `true` if the asset exists (200 response from any key), `false` only
    /// when every key reports not-found (404, or 400 with "Not found" message).
    /// Defaults to `true` if any key fails ambiguously (conservative:
    /// let the write fail instead of skipping a valid asset).
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built;
    /// failing requests are deliberately reported as a successful existence check.
    pub async fn asset_exists(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        let url = self
            .base_url
            .join(&format!("/api/assets/{asset_id}"))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let mut all_not_found = true;
        for client in &self.clients {
            let response = client.get(url.clone()).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => return Ok(true),
                Ok(resp) => {
                    let status = resp.status();
                    let is_not_found = status == StatusCode::NOT_FOUND
                        || (status == StatusCode::BAD_REQUEST
                            && resp
                                .text()
                                .await
                                .is_ok_and(|body| body.contains("Not found")));
                    if !is_not_found {
                        all_not_found = false;
                    }
                }
                Err(_) => all_not_found = false,
            }
        }

        if all_not_found {
            return Ok(false);
        }

        warn!("Could not confirm asset {asset_id} is missing; assuming it exists");
        Ok(true)
    }

    /// Gets full metadata for an asset including EXIF information.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    /// Tries all API keys until one succeeds.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    ///
    /// # Returns
    /// `AssetMetadata` containing all available metadata
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::HttpClientError`] when the request fails,
    /// [`AnalysisError::HttpError`] when the server answers with a non-success status,
    /// and [`AnalysisError::JsonParsing`] when the metadata body cannot be parsed.
    pub async fn get_asset_metadata(
        &self,
        asset_id: &Uuid,
    ) -> Result<AssetMetadata, AnalysisError> {
        let url = self
            .base_url
            .join(&format!("/api/assets/{asset_id}"))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;

        let mut last_error = None;
        for client in &self.clients {
            let response = client.get(url.clone()).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => {
                    let metadata: AssetMetadata =
                        resp.json()
                            .await
                            .map_err(|err| AnalysisError::JsonParsing {
                                subject: Subject::Asset(*asset_id),
                                error: format_error_chain(&err),
                            })?;

                    return Ok(metadata);
                }
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::Asset(*asset_id),
                        response: match resp.text().await {
                            Ok(text) => text,
                            Err(err) => {
                                warn!("Failed to read response body: {err}");
                                String::new()
                            }
                        },
                    });
                }
                Err(err) => {
                    last_error = Some(AnalysisError::HttpClientError {
                        asset_id: Some(*asset_id),
                        error: format_error_chain(&err),
                    });
                }
            }
        }

        Err(
            last_error.unwrap_or_else(|| AnalysisError::HttpClientError {
                asset_id: Some(*asset_id),
                error: "No API keys available".to_owned(),
            }),
        )
    }

    /// Gets the existing description for an asset, if any.
    ///
    /// Fetches asset metadata and extracts the `exif_info.description` field.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the target asset
    ///
    /// # Returns
    /// `Some(description)` if a non-empty description exists, `None` otherwise.
    ///
    /// # Errors
    /// Returns every error [`Self::get_asset_metadata`] can return:
    /// [`AnalysisError::InvalidConfig`], [`AnalysisError::HttpClientError`],
    /// [`AnalysisError::HttpError`], and [`AnalysisError::JsonParsing`].
    pub async fn get_description(&self, asset_id: &Uuid) -> Result<Option<String>, AnalysisError> {
        match self.get_asset_metadata(asset_id).await {
            Ok(metadata) => Ok(metadata
                .exif_info
                .and_then(|exif| exif.description)
                .filter(|desc| !desc.is_empty())),
            Err(err) => Err(err),
        }
    }
}
