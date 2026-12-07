use crate::{
    args::ThumbnailSize,
    error::{AnalysisError, Subject},
    utils::{default_headers, format_error_chain},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use log::{debug, info, warn};
use reqwest::{Client, RequestBuilder, Response, StatusCode, header::HeaderValue};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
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
    /// Immich user ID of the asset's owner (present in search results and asset lookups).
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub exif_info: Option<ExifInfo>,
    #[serde(default)]
    pub thumbhash: Option<String>,
    /// When the asset was uploaded to Immich (Immich ≥ 1.142; absent on older servers).
    #[serde(default)]
    pub created_at: Option<String>,
}

/// An asset listed before Immich generated its thumbnail, see [`AssetListing::pending`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingAsset {
    pub id: Uuid,
    /// Upload time, when the server reports it.
    pub created_at: Option<DateTime<Utc>>,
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

impl AssetMetadata {
    /// The asset's description, if it is set and non-empty.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.exif_info
            .as_ref()
            .and_then(|exif| exif.description.as_deref())
            .filter(|desc| !desc.is_empty())
    }
}

/// Result of listing assets across every configured API key.
#[derive(Debug, Clone, Default)]
pub struct AssetListing {
    /// De-duplicated assets, in the order the keys listed them.
    pub assets: Vec<AssetRef>,
    /// Number of keys whose listing failed. Their assets are missing from `assets`.
    pub failed_keys: usize,
    /// Assets listed without a generated thumbnail yet (no `thumbhash`), de-duplicated and
    /// excluding any asset another key listed with a thumbnail. Immich generates thumbnails in
    /// a job queue after the upload, so these usually become analyzable a little later.
    pub pending: Vec<PendingAsset>,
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

/// Where to send per-asset requests first.
///
/// Immich answers a key that cannot see an asset with `400 Not found or no asset.<perm> access`,
/// so trying keys in a fixed order wastes requests on every asset owned by user #2 and onward,
/// and treating the first such answer as final skips those assets entirely.
#[derive(Debug, Default)]
struct KeyRouting {
    /// Asset → what the listings told us about it.
    assets: HashMap<Uuid, AssetRoute>,
    /// Immich user ID → index of the key that belongs to that user.
    ///
    /// Learned from full listings that contain a single owner, and from successful writes
    /// (only the owner's key can update an asset, partner/shared access is read-only).
    user_keys: HashMap<Uuid, usize>,
}

#[derive(Debug, Clone, Copy)]
struct AssetRoute {
    /// Owner user ID, when Immich reported one.
    owner: Option<Uuid>,
    /// Index of the first key whose listing contained the asset.
    first_key: usize,
}

impl KeyRouting {
    fn preferred_key(&self, asset_id: &Uuid) -> Option<usize> {
        let route = self.assets.get(asset_id)?;
        route
            .owner
            .and_then(|owner| self.user_keys.get(&owner).copied())
            .or(Some(route.first_key))
    }
}

/// Failures collected while a per-asset request was tried with each key.
#[derive(Debug, Default)]
struct KeyFailures {
    /// The most significant failure so far, with its rank.
    worst: Option<(u8, AnalysisError)>,
    attempts: usize,
    not_found: usize,
}

impl KeyFailures {
    /// Records one key's failure.
    ///
    /// Ranking keeps a transient failure (5xx, 429, connection error) from being hidden by
    /// another key's "not found": the former is retryable, the latter is not.
    fn record(&mut self, error: AnalysisError, not_found: bool) {
        self.attempts = self.attempts.saturating_add(1);
        if not_found {
            self.not_found = self.not_found.saturating_add(1);
        }
        let rank = if error.is_retryable() {
            3
        } else if matches!(
            &error,
            AnalysisError::HttpError { status, .. }
                if *status == StatusCode::UNAUTHORIZED || *status == StatusCode::FORBIDDEN
        ) {
            2
        } else {
            u8::from(!not_found)
        };
        if self.worst.as_ref().is_none_or(|(worst, _)| rank > *worst) {
            self.worst = Some((rank, error));
        }
    }

    /// `true` when every key answered "not found".
    const fn all_not_found(&self) -> bool {
        self.attempts > 0 && self.not_found == self.attempts
    }

    /// The failure worth reporting (the owner key's, unless another key's was more significant).
    fn into_error(self, asset_id: Uuid) -> AnalysisError {
        self.worst.map_or_else(
            || AnalysisError::ImmichConnectionError {
                asset_id: Some(asset_id),
                error: "No API keys available".to_owned(),
            },
            |(_, error)| error,
        )
    }

    /// Like [`Self::into_error`], but reports [`AnalysisError::AssetNotFound`] when every key
    /// answered "not found" — use for lookups where that is a definitive answer.
    fn into_lookup_error(self, asset_id: Uuid) -> AnalysisError {
        if self.all_not_found() {
            AnalysisError::AssetNotFound { asset_id }
        } else {
            self.into_error(asset_id)
        }
    }
}

/// Assets one key listed, with their owners.
struct KeyListing {
    assets: Vec<(Uuid, Option<Uuid>)>,
    /// Assets without a generated thumbnail yet.
    pending: Vec<PendingAsset>,
}

/// Immich's "not found" answers: a plain 404, or the 400 its access checks return for an asset
/// the key cannot see (`Not found or no asset.read access`).
fn is_not_found(status: StatusCode, body: &str) -> bool {
    status == StatusCode::NOT_FOUND
        || (status == StatusCode::BAD_REQUEST && body.contains("Not found"))
}

/// Response of `GET /api/users/me` (only the field used for log labels).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MyUser {
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    is_admin: bool,
}

/// The Immich user behind one API key, from `GET /api/users/me`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyUser {
    /// Immich user ID.
    pub id: Uuid,
    /// Display name, `None` when empty.
    pub name: Option<String>,
    /// Whether the user is an Immich admin (needed to create notifications).
    pub is_admin: bool,
}

/// One notification for the bell in Immich's web UI, sent with
/// [`ApiProvider::create_notification`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImmichNotification {
    /// Immich user who sees it.
    pub user_id: Uuid,
    pub title: String,
    pub description: String,
    /// `success`, `warning`, `error` or `info`.
    pub level: &'static str,
    /// Always `Custom`.
    #[serde(rename = "type")]
    pub kind: &'static str,
}

async fn read_error_body(response: Response) -> String {
    response.text().await.unwrap_or_else(|err| {
        warn!("Failed to read Immich error response body: {err}");
        String::new()
    })
}

/// Provider for accessing Immich data via the REST API.
/// Supports multiple API keys for multi-user setups.
///
/// Per-asset requests go to the key most likely to own the asset first (see [`KeyRouting`]),
/// then to the remaining keys. Clones share the routing state.
#[derive(Clone)]
pub struct ApiProvider {
    /// HTTP clients with authentication headers (one per API key)
    clients: Vec<Client>,
    /// Base URL of the Immich server (e.g., "<https://immich.example.com>")
    base_url: Url,
    /// Learned asset → key routing, shared between clones.
    routing: Arc<Mutex<KeyRouting>>,
    /// Immich user name behind each key (same order as `clients`), filled by
    /// [`Self::resolve_key_names`]; `None` until resolved or when the lookup failed.
    key_names: Arc<Mutex<Vec<Option<String>>>>,
    /// Immich user behind each key (same order as `clients`), filled by
    /// [`Self::resolve_key_names`]; `None` until resolved or when the lookup failed.
    key_users: Arc<Mutex<Vec<Option<KeyUser>>>>,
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

    /// Default timeout for every Immich request (`--immich-timeout`).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);

    /// Creates a new Immich API provider with [`Self::DEFAULT_TIMEOUT`].
    ///
    /// # Errors
    /// Same as [`Self::with_timeout`].
    pub fn new(base_url_str: &str, api_keys: &[String]) -> Result<Self, AnalysisError> {
        Self::with_timeout(base_url_str, api_keys, Self::DEFAULT_TIMEOUT)
    }

    /// Creates a new Immich API provider.
    ///
    /// # Arguments
    /// * `base_url` - Base URL of the Immich server. A path prefix (`https://host/immich`) is
    ///   kept: endpoints are resolved below it.
    /// * `api_keys` - List of API keys for authentication (created in Immich web UI)
    /// * `timeout` - Timeout for each Immich request, including the thumbnail download
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when `base_url_str` is not a valid URL or `api_keys` is empty,
    /// [`AnalysisError::InvalidApiKey`] when a key contains characters that are invalid in an HTTP header,
    /// and [`AnalysisError::HttpClientError`] when the HTTP client cannot be built.
    pub fn with_timeout(
        base_url_str: &str,
        api_keys: &[String],
        timeout: Duration,
    ) -> Result<Self, AnalysisError> {
        let mut base_url =
            Url::parse(base_url_str).map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })?;
        // `Url::join` replaces the last path segment unless the base ends with `/`, which
        // would turn `https://host/immich` + `api/...` into `https://host/api/...`.
        if !base_url.path().ends_with('/') {
            let with_slash = format!("{}/", base_url.path());
            base_url.set_path(&with_slash);
        }

        let clients: Vec<Client> = api_keys
            .iter()
            .map(|api_key| {
                let mut headers = default_headers();
                let header_value =
                    HeaderValue::from_str(api_key).map_err(|_| AnalysisError::InvalidApiKey)?;
                headers.insert("x-api-key", header_value);

                Client::builder()
                    .default_headers(headers)
                    .timeout(timeout)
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

        let key_names = Arc::new(Mutex::new(vec![None; clients.len()]));
        let key_users = Arc::new(Mutex::new(vec![None; clients.len()]));
        Ok(Self {
            clients,
            base_url,
            routing: Arc::default(),
            key_names,
            key_users,
        })
    }

    /// Log label for `key`: its 1-based number plus the owner's name once known,
    /// e.g. `1 (Eric)` or just `2`. Never contains the key itself.
    #[must_use]
    pub fn key_label(&self, key: usize) -> String {
        let number = key.saturating_add(1);
        let names = self
            .key_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        names
            .get(key)
            .and_then(Option::as_deref)
            .map_or_else(|| number.to_string(), |name| format!("{number} ({name})"))
    }

    /// Who an asset belongs to, for log lines: the user name behind the key that owns it (or,
    /// when the owner has no configured key, the first key that listed it), or `key #N` when
    /// that key's name is unknown. `None` with a single key (nothing to tell apart) or for an
    /// asset no listing has reported.
    #[must_use]
    pub fn asset_owner_label(&self, asset_id: &Uuid) -> Option<String> {
        if self.clients.len() < 2 {
            return None;
        }
        let key = self.routing().preferred_key(asset_id)?;
        let names = self
            .key_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some(
            names
                .get(key)
                .and_then(Option::as_deref)
                .map_or_else(|| format!("key #{}", key.saturating_add(1)), str::to_owned),
        )
    }

    /// `asset_id` prefixed with its owner for log lines, e.g.
    /// `[Eric Rickin] 944b4553-bba4-427d-9429-9ca94a76858f`; the bare ID when
    /// [`Self::asset_owner_label`] has nothing to add.
    #[must_use]
    pub fn asset_label(&self, asset_id: &Uuid) -> String {
        self.asset_owner_label(asset_id).map_or_else(
            || asset_id.to_string(),
            |owner| format!("[{owner}] {asset_id}"),
        )
    }

    /// Looks up the Immich user behind every key via `GET /api/users/me`, so log lines can
    /// name the person (`key #1 (Eric)`). Best-effort: a key whose lookup fails — typically
    /// because it lacks the `user.read` permission — keeps its plain number.
    pub async fn resolve_key_names(&self) {
        let Ok(url) = self.endpoint("/api/users/me") else {
            return;
        };
        for (key, client) in self.clients.iter().enumerate() {
            let number = key.saturating_add(1);
            let name = match client.get(url.clone()).send().await {
                Ok(response) if response.status().is_success() => {
                    match response.json::<MyUser>().await {
                        Ok(user) => {
                            let name =
                                Some(user.name.trim().to_owned()).filter(|name| !name.is_empty());
                            if let Some(id) = user.id
                                && let Some(slot) = self.lock_key_users().get_mut(key)
                            {
                                *slot = Some(KeyUser {
                                    id,
                                    name: name.clone(),
                                    is_admin: user.is_admin,
                                });
                            }
                            name
                        }
                        Err(err) => {
                            warn!(
                                "Immich key #{number}: could not parse its user: {}",
                                format_error_chain(&err)
                            );
                            None
                        }
                    }
                }
                Ok(response) => {
                    warn!(
                        "Immich key #{number}: could not read its user name (HTTP {}); grant the key the `user.read` permission to show names in logs",
                        response.status()
                    );
                    None
                }
                Err(err) => {
                    warn!(
                        "Immich key #{number}: user lookup failed: {}",
                        format_error_chain(&err)
                    );
                    None
                }
            };
            if let Some(user_name) = name {
                info!("Immich key #{number} belongs to {user_name}");
                if let Some(slot) = self
                    .key_names
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_mut(key)
                {
                    *slot = Some(user_name);
                }
            }
        }
    }

    fn lock_key_users(&self) -> MutexGuard<'_, Vec<Option<KeyUser>>> {
        self.key_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The Immich user behind `key`, once [`Self::resolve_key_names`] has looked it up.
    #[must_use]
    pub fn key_user(&self, key: usize) -> Option<KeyUser> {
        self.lock_key_users().get(key).cloned().flatten()
    }

    /// Every resolved key user, in key order (a user with two keys appears twice).
    #[must_use]
    pub fn key_users(&self) -> Vec<KeyUser> {
        self.lock_key_users().iter().flatten().cloned().collect()
    }

    /// The first key that belongs to an Immich admin: the only kind that may create
    /// notifications.
    #[must_use]
    pub fn admin_key(&self) -> Option<usize> {
        self.lock_key_users()
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|user| user.is_admin))
    }

    /// The Immich user who owns `asset_id`: the owner the listing reported, or else the user
    /// behind the first key that listed it. `None` for an asset no listing has reported, or
    /// when neither is known.
    #[must_use]
    pub fn asset_owner_user(&self, asset_id: &Uuid) -> Option<Uuid> {
        let route = *self.routing().assets.get(asset_id)?;
        route
            .owner
            .or_else(|| self.key_user(route.first_key).map(|user| user.id))
    }

    /// Creates a notification in Immich's web UI (the bell) with the first admin key.
    ///
    /// Calls `POST /api/admin/notifications`, which needs an admin key with the
    /// `notification.create` permission.
    ///
    /// # Errors
    /// [`AnalysisError::InvalidConfig`] when no key belongs to an admin (or the users were not
    /// resolved), [`AnalysisError::ImmichConnectionError`] when Immich cannot be reached, and
    /// [`AnalysisError::HttpError`] for any non-success answer (403: the key lacks
    /// `notification.create`).
    pub async fn create_notification(
        &self,
        notification: &ImmichNotification,
    ) -> Result<(), AnalysisError> {
        let key = self
            .admin_key()
            .ok_or_else(|| AnalysisError::InvalidConfig {
                error: "no Immich API key belongs to an admin, so notifications cannot be created"
                    .to_owned(),
            })?;
        let client = self
            .clients
            .get(key)
            .ok_or_else(|| AnalysisError::InvalidConfig {
                error: format!("Immich key #{} is missing", key.saturating_add(1)),
            })?;
        let url = self.endpoint("/api/admin/notifications")?;
        let response = client
            .post(url)
            .json(notification)
            .send()
            .await
            .map_err(|err| AnalysisError::ImmichConnectionError {
                asset_id: None,
                error: format_error_chain(&err),
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(AnalysisError::HttpError {
            status,
            subject: Subject::Notification,
            response: read_error_body(response).await,
        })
    }

    /// Locks the routing table; a poisoned lock is recovered (the table is only a hint).
    fn routing(&self) -> MutexGuard<'_, KeyRouting> {
        self.routing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Key indices to try for `asset_id`: the preferred key first, then the rest in order.
    fn key_order(&self, asset_id: &Uuid) -> Vec<usize> {
        let key_count = self.clients.len();
        let preferred = self
            .routing()
            .preferred_key(asset_id)
            .filter(|&key| key < key_count);
        preferred
            .into_iter()
            .chain((0..key_count).filter(|&key| Some(key) != preferred))
            .collect()
    }

    /// Remembers that `key` successfully wrote `asset_id`, which proves it belongs to the owner.
    fn learn_writer(&self, asset_id: &Uuid, key: usize) {
        let mut guard = self.routing();
        let routing = &mut *guard;
        let route = routing.assets.entry(*asset_id).or_insert(AssetRoute {
            owner: None,
            first_key: key,
        });
        route.first_key = key;
        let learned = route
            .owner
            .filter(|owner| routing.user_keys.insert(*owner, key) != Some(key));
        drop(guard);
        if let Some(owner) = learned {
            debug!(
                "Immich user {owner} is served by key #{}",
                self.key_label(key)
            );
        }
    }

    /// Sends a per-asset request, trying keys in [`Self::key_order`] until one answers 2xx.
    ///
    /// Returns the index of the key that succeeded together with its response.
    async fn send_for_asset<F>(
        &self,
        asset_id: &Uuid,
        build: F,
    ) -> Result<(usize, Response), KeyFailures>
    where
        F: Fn(&Client) -> RequestBuilder,
    {
        let mut failures = KeyFailures::default();
        for key in self.key_order(asset_id) {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            match build(client).send().await {
                Ok(response) if response.status().is_success() => return Ok((key, response)),
                Ok(response) => {
                    let status = response.status();
                    let body = read_error_body(response).await;
                    debug!(
                        "Immich key #{}: HTTP {status} for asset {asset_id}: {body}",
                        self.key_label(key)
                    );
                    let not_found = is_not_found(status, &body);
                    failures.record(
                        AnalysisError::HttpError {
                            status,
                            subject: Subject::Asset(*asset_id),
                            response: body,
                        },
                        not_found,
                    );
                }
                Err(err) => {
                    let error = format_error_chain(&err);
                    debug!(
                        "Immich key #{}: request for asset {asset_id} failed: {error}",
                        self.key_label(key)
                    );
                    failures.record(
                        AnalysisError::ImmichConnectionError {
                            asset_id: Some(*asset_id),
                            error,
                        },
                        false,
                    );
                }
            }
        }
        Err(failures)
    }

    /// Builds `{base_url}{path}`, keeping any path prefix of the base URL.
    fn endpoint(&self, path: &str) -> Result<Url, AnalysisError> {
        self.base_url
            .join(path.trim_start_matches('/'))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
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
    /// and [`AnalysisError::ImmichConnectionError`] when the timeout is exceeded before the
    /// server answers with `"pong"`.
    pub async fn wait_until_ready(
        &self,
        timeout_secs: u64,
        retry_interval: u64,
    ) -> Result<(), AnalysisError> {
        let ping_url = self.endpoint("/api/server/ping")?;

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
                return Err(AnalysisError::ImmichConnectionError {
                    asset_id: None,
                    error: format!(
                        "Timed out waiting for Immich after {timeout_secs}s: {last_err}"
                    ),
                });
            }

            info!("Attempt {attempt}, retrying in {retry_interval}s (last error: {last_err})");
            tokio::time::sleep(Duration::from_secs(retry_interval)).await;
        }
    }

    /// Fetches the analyzable assets from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission) once per API key.
    /// Assets whose `thumbhash` is missing are skipped, and assets visible to several keys are
    /// returned once. A key whose listing fails is logged and skipped.
    ///
    /// # Returns
    /// `Vec<AssetRef>` containing the IDs of the analyzable assets.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built, and the
    /// last key's error ([`AnalysisError::ImmichConnectionError`], [`AnalysisError::HttpError`]
    /// or [`AnalysisError::JsonParsing`]) when **every** key's listing failed.
    pub async fn get_assets(&self) -> Result<Vec<AssetRef>, AnalysisError> {
        self.list_assets(None).await.map(|listing| listing.assets)
    }

    /// Fetches the analyzable assets created after a specific timestamp from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    /// Uses the `createdAfter` filter to retrieve only assets added to Immich
    /// after the specified date. This is useful for incremental polling in monitor mode.
    /// Same multi-key behavior as [`Self::get_assets`].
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
    /// Same as [`Self::get_assets`].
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
        self.list_assets(Some(&since.into()))
            .await
            .map(|listing| listing.assets)
    }

    /// Lists analyzable assets across every key, reporting how many keys failed.
    ///
    /// `since` limits the listing to assets created after that ISO 8601 timestamp. Callers that
    /// poll incrementally should not advance their cutoff while `failed_keys > 0`, or the failed
    /// keys' assets from that window are never seen.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built, and the
    /// last key's error when every key's listing failed.
    pub async fn list_assets(&self, since: Option<&str>) -> Result<AssetListing, AnalysisError> {
        let search_url = self.endpoint("/api/search/metadata")?;

        let mut listing = AssetListing::default();
        let mut seen: HashSet<Uuid> = HashSet::new();
        let mut pending: Vec<PendingAsset> = Vec::new();
        let mut pending_seen: HashSet<Uuid> = HashSet::new();
        let mut last_error = None;

        for (key, client) in self.clients.iter().enumerate() {
            match Self::list_assets_for_key(client, &search_url, since).await {
                Ok(key_listing) => {
                    pending.extend(
                        key_listing
                            .pending
                            .iter()
                            .copied()
                            .filter(|asset| pending_seen.insert(asset.id)),
                    );
                    let total = key_listing.assets.len();
                    let new = self.record_listing(
                        key,
                        &key_listing.assets,
                        since.is_none(),
                        &mut seen,
                        &mut listing.assets,
                    );
                    let summary = rust_i18n::t!(
                        "immich.key_listing_summary",
                        key = self.key_label(key),
                        total = total,
                        new = new,
                        shared = total.saturating_sub(new)
                    );
                    // Monitor mode polls every few seconds: keep incremental summaries at debug.
                    if since.is_none() {
                        info!("{summary}");
                    } else {
                        debug!("{summary}");
                    }
                }
                Err(err) => {
                    warn!(
                        "{}",
                        rust_i18n::t!(
                            "immich.key_listing_failed",
                            key = self.key_label(key),
                            error = err.user_message()
                        )
                    );
                    listing.failed_keys = listing.failed_keys.saturating_add(1);
                    last_error = Some(err);
                }
            }
        }

        if listing.failed_keys == self.clients.len()
            && let Some(err) = last_error
        {
            return Err(err);
        }

        // An asset another key listed with a thumbnail is ready, not pending.
        pending.retain(|asset| !seen.contains(&asset.id));
        if !pending.is_empty() {
            let message = format!(
                "Skipped {} asset(s) without a generated thumbnail yet",
                pending.len()
            );
            // Monitor mode re-checks these on every poll: keep its repeats at debug.
            if since.is_none() {
                info!("{message}");
            } else {
                debug!("{message}");
            }
        }
        listing.pending = pending;

        Ok(listing)
    }

    /// Fully paginates `POST /api/search/metadata` for one key.
    async fn list_assets_for_key(
        client: &Client,
        search_url: &Url,
        since: Option<&str>,
    ) -> Result<KeyListing, AnalysisError> {
        let mut listing = KeyListing {
            assets: Vec::new(),
            pending: Vec::new(),
        };
        let mut page: usize = 1;
        loop {
            let mut body = serde_json::json!({
                "page": page,
                "size": Self::PAGE_SIZE,
                "withExif": true,
            });
            if let Some(since_val) = since
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert(
                    "createdAfter".to_owned(),
                    serde_json::Value::String(since_val.to_owned()),
                );
            }

            let response = client
                .post(search_url.clone())
                .json(&body)
                .send()
                .await
                .map_err(|err| AnalysisError::ImmichConnectionError {
                    asset_id: None,
                    error: format_error_chain(&err),
                })?;

            if !response.status().is_success() {
                let status = response.status();
                return Err(AnalysisError::HttpError {
                    status,
                    subject: Subject::AssetsList,
                    response: read_error_body(response).await,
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
                let Ok(asset_id) = Uuid::parse_str(&item.id) else {
                    // One malformed ID must not hide the rest of the library.
                    warn!("Skipping asset with malformed ID {:?}", item.id);
                    continue;
                };
                if item.thumbhash.is_none_or(|hash| hash.is_empty()) {
                    debug!("Skipping asset {asset_id} without a generated thumbnail yet");
                    listing.pending.push(PendingAsset {
                        id: asset_id,
                        created_at: item
                            .created_at
                            .as_deref()
                            .and_then(|created| DateTime::parse_from_rfc3339(created).ok())
                            .map(|created| created.with_timezone(&Utc)),
                    });
                    continue;
                }
                let owner = item
                    .owner_id
                    .as_deref()
                    .and_then(|owner| Uuid::parse_str(owner).ok());
                listing.assets.push((asset_id, owner));
            }

            if search_result.assets.next_page.is_none() {
                break;
            }
            page = page.saturating_add(1);
        }
        Ok(listing)
    }

    /// Merges one key's listing into the routing table and the de-duplicated output.
    ///
    /// Returns how many of the key's assets were not already listed by an earlier key.
    fn record_listing(
        &self,
        key: usize,
        listed: &[(Uuid, Option<Uuid>)],
        full_listing: bool,
        seen: &mut HashSet<Uuid>,
        out: &mut Vec<AssetRef>,
    ) -> usize {
        let mut new = 0_usize;
        let mut owners: HashSet<Uuid> = HashSet::new();
        let mut guard = self.routing();
        let routing = &mut *guard;
        for &(id, owner) in listed {
            if let Some(owner_id) = owner {
                owners.insert(owner_id);
            }
            if seen.insert(id) {
                out.push(AssetRef { id });
                new = new.saturating_add(1);
            }
            routing
                .assets
                .entry(id)
                .and_modify(|route| {
                    if route.owner.is_none() {
                        route.owner = owner;
                    }
                })
                .or_insert(AssetRoute {
                    owner,
                    first_key: key,
                });
        }
        // A full listing with exactly one owner (no partner assets) identifies the key's user.
        // Incremental listings are too small a sample to conclude that.
        if full_listing
            && owners.len() == 1
            && let Some(&owner) = owners.iter().next()
        {
            routing.user_keys.entry(owner).or_insert(key);
        }
        drop(guard);
        new
    }

    /// Gets the raw thumbnail bytes for an asset.
    ///
    /// Calls `GET /api/assets/{id}/thumbnail?size={preview|thumbnail|fullsize}`
    /// (requires `asset.view` permission).
    /// Tries the asset's owner key first, then the other keys.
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
    /// [`AnalysisError::ImmichConnectionError`] when the request or the body transfer fails,
    /// and [`AnalysisError::HttpError`] when every key answers with a non-success status.
    pub async fn get_thumbnail_bytes(
        &self,
        asset_id: &Uuid,
        thumbnail_size: ThumbnailSize,
    ) -> Result<Bytes, AnalysisError> {
        let url = self.endpoint(&format!(
            "/api/assets/{asset_id}/thumbnail?size={thumbnail_size}"
        ))?;

        let (_, response) = self
            .send_for_asset(asset_id, |client| client.get(url.clone()))
            .await
            .map_err(|failures| failures.into_error(*asset_id))?;

        response
            .bytes()
            .await
            .map_err(|err| AnalysisError::ImmichConnectionError {
                asset_id: Some(*asset_id),
                error: format_error_chain(&err),
            })
    }

    /// Updates the description for an asset.
    ///
    /// Calls `PUT /api/assets/{id}` (requires `asset.update` permission).
    /// Tries the asset's owner key first, then the other keys; the key that succeeds is
    /// remembered as the owner's key.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    /// * `description` - New description text
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::ImmichConnectionError`] when the request fails,
    /// and [`AnalysisError::HttpError`] when every key answers with a non-success status.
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

        let url = self.endpoint(&format!("/api/assets/{asset_id}"))?;
        let body = UpdateRequest { description };

        match self
            .send_for_asset(asset_id, |client| client.put(url.clone()).json(&body))
            .await
        {
            Ok((key, _)) => {
                self.learn_writer(asset_id, key);
                Ok(())
            }
            Err(failures) => {
                if failures.all_not_found() {
                    warn!(
                        "No configured Immich key can update asset {asset_id}: its owner has no \
                         key here (partner/shared access is read-only) or the key lacks asset.update"
                    );
                }
                Err(failures.into_error(*asset_id))
            }
        }
    }

    /// Checks if an asset already has a description via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    ///
    /// # Returns
    /// `true` if description exists and is non-empty, `false` otherwise.
    ///
    /// # Errors
    /// Returns every error [`Self::get_asset_metadata`] can return.
    pub async fn has_description(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        self.get_description(asset_id)
            .await
            .map(|desc| desc.is_some())
    }

    /// Checks if an asset exists via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    ///
    /// # Returns
    /// `true` if any key can read the asset, `false` only if **every** key answered "not found".
    /// Defaults to `true` on other failures (conservative: let the write fail instead of skipping
    /// a valid asset); those failures are logged.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built;
    /// failing requests are deliberately reported as a successful existence check.
    pub async fn asset_exists(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        match self.get_asset_metadata(asset_id).await {
            Ok(_) => Ok(true),
            Err(AnalysisError::AssetNotFound { .. }) => Ok(false),
            Err(err @ AnalysisError::InvalidConfig { .. }) => Err(err),
            Err(err) => {
                warn!(
                    "Could not check whether asset {asset_id} exists, assuming it does: {}",
                    err.user_message()
                );
                Ok(true)
            }
        }
    }

    /// Gets full metadata for an asset including EXIF information.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    /// Tries the asset's owner key first, then the other keys.
    ///
    /// # Returns
    /// `AssetMetadata` containing all available metadata
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::AssetNotFound`] when every key answers "not found",
    /// [`AnalysisError::ImmichConnectionError`] when the request fails,
    /// [`AnalysisError::HttpError`] when a key answers with another non-success status,
    /// and [`AnalysisError::JsonParsing`] when the metadata body cannot be parsed.
    pub async fn get_asset_metadata(
        &self,
        asset_id: &Uuid,
    ) -> Result<AssetMetadata, AnalysisError> {
        let url = self.endpoint(&format!("/api/assets/{asset_id}"))?;

        let (_, response) = self
            .send_for_asset(asset_id, |client| client.get(url.clone()))
            .await
            .map_err(|failures| failures.into_lookup_error(*asset_id))?;

        response
            .json()
            .await
            .map_err(|err| AnalysisError::JsonParsing {
                subject: Subject::Asset(*asset_id),
                error: format_error_chain(&err),
            })
    }

    /// Gets the existing description for an asset, if any.
    ///
    /// # Returns
    /// `Some(description)` if a non-empty description exists, `None` otherwise.
    ///
    /// # Errors
    /// Returns every error [`Self::get_asset_metadata`] can return.
    pub async fn get_description(&self, asset_id: &Uuid) -> Result<Option<String>, AnalysisError> {
        self.get_asset_metadata(asset_id)
            .await
            .map(|metadata| metadata.description().map(ToOwned::to_owned))
    }
}
