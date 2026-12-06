use crate::{
    args::ThumbnailSize,
    error::{AnalysisError, Subject},
    utils::{default_headers, format_error_chain},
};
use bytes::Bytes;
use log::{debug, info, warn};
use reqwest::{Client, StatusCode, header::HeaderValue};
use serde::Deserialize;
use std::time::{Duration, Instant};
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
    #[serde(default)]
    pub original_file_name: Option<String>,
    #[serde(default)]
    pub file_created_at: Option<String>,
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

/// Provider for accessing Immich data via the REST API.
/// Supports multiple API keys for multi-user setups.
#[derive(Clone)]
pub struct ApiProvider {
    /// HTTP clients with authentication headers (one per API key)
    clients: Vec<Client>,
    /// Base URL of the Immich server (e.g., "<https://immich.example.com>")
    base_url: Url,
}

impl std::fmt::Debug for ApiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiProvider")
            .field("base_url", &self.base_url)
            .field("clients", &format!("{} clients", self.clients.len()))
            .finish()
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

        Ok(Self { clients, base_url })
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
        let mut filters = serde_json::Map::new();
        if let Some(since_val) = since {
            filters.insert(
                "createdAfter".to_owned(),
                serde_json::Value::String(since_val),
            );
        }
        let mut all_assets = Vec::new();
        let mut skipped = 0_usize;
        for item in self.search_items(&filters).await? {
            if item.thumbhash.is_none_or(|hash| hash.is_empty()) {
                skipped = skipped.saturating_add(1);
                debug!("Skipping asset {} without a generated thumbnail", item.id);
                continue;
            }
            let asset_id = Uuid::parse_str(&item.id).map_err(|_| AnalysisError::InvalidUuid {
                asset_id: item.id.clone(),
            })?;
            all_assets.push(AssetRef { id: asset_id });
        }

        if skipped > 0 {
            info!("Skipped {skipped} asset(s) without a generated thumbnail");
        }

        Ok(all_assets)
    }

    /// Finds the assets whose description contains `text` (as Immich's description search
    /// matches it), with their current description. Searches every API key's library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built,
    /// [`AnalysisError::HttpClientError`] or [`AnalysisError::HttpError`] when a request fails,
    /// and [`AnalysisError::JsonParsing`] when a response cannot be read.
    pub async fn find_by_description(
        &self,
        text: &str,
    ) -> Result<Vec<(Uuid, String)>, AnalysisError> {
        let mut filters = serde_json::Map::new();
        filters.insert(
            "description".to_owned(),
            serde_json::Value::String(text.to_owned()),
        );
        Ok(self
            .search_items(&filters)
            .await?
            .into_iter()
            .filter_map(|item| {
                let description = item.exif_info?.description?;
                Some((Uuid::parse_str(&item.id).ok()?, description))
            })
            .collect())
    }

    /// Picks a random asset that has a thumbnail, from the first library that has one.
    ///
    /// Calls `POST /api/search/random` (requires `asset.read` permission).
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the URL cannot be built,
    /// [`AnalysisError::HttpError`] or [`AnalysisError::HttpClientError`] when no library
    /// answers, and [`AnalysisError::JsonParsing`] when an answer cannot be read.
    pub async fn random_asset(&self) -> Result<Option<Uuid>, AnalysisError> {
        let url = self.base_url.join("/api/search/random").map_err(|err| {
            AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            }
        })?;
        let mut last_error = None;
        for client in &self.clients {
            let response = client
                .post(url.clone())
                .json(&serde_json::json!({ "size": 5_i32, "type": "IMAGE" }))
                .send()
                .await;
            match response {
                Ok(resp) if resp.status().is_success() => {
                    let items: Vec<AssetResponse> =
                        resp.json()
                            .await
                            .map_err(|err| AnalysisError::JsonParsing {
                                subject: Subject::AssetsList,
                                error: format_error_chain(&err),
                            })?;
                    if let Some(id) = items
                        .into_iter()
                        .filter(|item| item.thumbhash.as_ref().is_some_and(|hash| !hash.is_empty()))
                        .find_map(|item| Uuid::parse_str(&item.id).ok())
                    {
                        return Ok(Some(id));
                    }
                }
                Ok(resp) => {
                    last_error = Some(AnalysisError::HttpError {
                        status: resp.status(),
                        subject: Subject::AssetsList,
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
        last_error.map_or(Ok(None), Err)
    }

    /// One page of the assets whose description contains `text`, across every API key's
    /// library (each library contributes its page `page`). Returns the assets and whether a
    /// next page exists.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    ///
    /// # Errors
    /// Same as [`ApiProvider::find_by_description`].
    pub async fn description_page(
        &self,
        text: &str,
        page: usize,
        size: usize,
    ) -> Result<(Vec<AssetResponse>, bool), AnalysisError> {
        let mut filters = serde_json::Map::new();
        filters.insert(
            "description".to_owned(),
            serde_json::Value::String(text.to_owned()),
        );
        let mut items = Vec::new();
        let mut has_more = false;
        for client in &self.clients {
            let result = self.search_page(client, &filters, page, size).await?;
            has_more = has_more || result.next_page.is_some();
            items.extend(result.items);
        }
        Ok((items, has_more))
    }

    /// Runs `POST /api/search/metadata` with `filters` for every API key, following pages.
    async fn search_items(
        &self,
        filters: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Vec<AssetResponse>, AnalysisError> {
        let mut items = Vec::new();
        for client in &self.clients {
            let mut page: usize = 1;
            loop {
                let result = self
                    .search_page(client, filters, page, Self::PAGE_SIZE)
                    .await?;
                if result.items.is_empty() {
                    break;
                }
                let last_page = result.next_page.is_none();
                items.extend(result.items);
                if last_page {
                    break;
                }
                page = page.saturating_add(1);
            }
        }
        Ok(items)
    }

    /// Runs one `POST /api/search/metadata` request.
    async fn search_page(
        &self,
        client: &Client,
        filters: &serde_json::Map<String, serde_json::Value>,
        page: usize,
        size: usize,
    ) -> Result<AssetSearchResult, AnalysisError> {
        let search_url = self.base_url.join("/api/search/metadata").map_err(|err| {
            AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            }
        })?;
        let mut body = serde_json::json!({
            "page": page,
            "size": size,
            "withExif": true,
        });
        if let Some(obj) = body.as_object_mut() {
            obj.extend(filters.clone());
        }

        let response = client
            .post(search_url)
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
        Ok(search_result.assets)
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
    /// `true` if the asset exists (200 response), `false` if not found (400/404 with "Not found" message).
    /// Defaults to `true` if all keys fail (conservative: let the write fail instead of skipping a valid asset).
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

        for client in &self.clients {
            let response = client.get(url.clone()).send().await;

            match response {
                Ok(resp) if resp.status().is_success() => return Ok(true),
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::NOT_FOUND {
                        return Ok(false);
                    }
                    if status == StatusCode::BAD_REQUEST
                        && let Ok(body) = resp.text().await
                        && body.contains("Not found")
                    {
                        return Ok(false);
                    }
                }
                Err(_) => {}
            }
        }

        warn!("All API clients failed to check asset {asset_id}, assuming it exists");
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
