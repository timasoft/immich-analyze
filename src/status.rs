//! Optional status page: shows the assets being described right now (with their thumbnails),
//! the latest results, counters, throughput and an estimated finish time.
//!
//! Processing code reports to a process-wide tracker through [`asset_started`],
//! [`asset_finished`] and [`set_batch_total`]; [`start_status_server`] serves the page, a JSON
//! snapshot and the thumbnails it keeps in memory. The server is off unless a port is given.
//!
//! The page can also pause and resume processing ([`set_paused`]): processing loops call
//! [`wait_while_paused`] before starting an asset, so assets already in progress finish
//! normally. Processing always starts unpaused.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use log::{error, info, warn};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use crate::health::mark_activity;
use crate::host_manager::HostManager;
use crate::settings::{self, Tunables};
use std::sync::Arc;

/// Largest request accepted by the status server (the settings form sends the prompt).
const MAX_REQUEST_BYTES: usize = 0x0001_0000;

static HOST_MANAGER: OnceLock<Arc<HostManager>> = OnceLock::new();

/// Lets the status page list the models served by the AI hosts (`/api/models`).
pub fn set_host_manager(host_manager: Arc<HostManager>) {
    if HOST_MANAGER.set(host_manager).is_err() {
        warn!("Status page host manager already set");
    }
}

/// Number of finished assets (described, blocked or failed) kept for the page.
pub const RECENT_CAPACITY: usize = 12;
/// Window used to compute the throughput, in seconds.
pub const RATE_WINDOW_SECS: u64 = 3600;
/// Processing time needed before an estimated finish time is given, in seconds.
pub const MIN_ETA_WINDOW_SECS: u64 = 600;

const PAGE: &str = include_str!("status.html");

/// Where an asset came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The initial pass over the existing library (batch or combined mode).
    Batch,
    /// An asset picked up by monitor mode.
    Monitor,
}

/// How the processing of an asset ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "lowercase")]
pub enum Outcome {
    /// A description was written; carries the model's text.
    Described(String),
    /// Nothing to do (already described, or the asset disappeared).
    Skipped,
    /// The provider refused the image for good; carries the reason.
    Blocked(String),
    /// Processing failed; carries the error message.
    Failed(String),
}

struct Running {
    asset_id: Uuid,
    source: Source,
    started_at: u64,
    thumbnail: Bytes,
}

struct Completed {
    asset_id: Uuid,
    source: Source,
    started_at: u64,
    finished_at: u64,
    outcome: Outcome,
    thumbnail: Bytes,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Counters {
    described: u64,
    skipped: u64,
    blocked: u64,
    failed: u64,
}

impl Counters {
    const fn record(&mut self, outcome: &Outcome) {
        let counter = match outcome {
            Outcome::Described(_) => &mut self.described,
            Outcome::Skipped => &mut self.skipped,
            Outcome::Blocked(_) => &mut self.blocked,
            Outcome::Failed(_) => &mut self.failed,
        };
        *counter = counter.saturating_add(1);
    }

    const fn done(self) -> u64 {
        self.described
            .saturating_add(self.skipped)
            .saturating_add(self.blocked)
            .saturating_add(self.failed)
    }
}

struct Tracker {
    started_at: u64,
    processing_since: Option<u64>,
    batch_listing: bool,
    batch_total: Option<u64>,
    batch: Counters,
    monitor: Counters,
    running: Vec<Running>,
    recent: VecDeque<Completed>,
    described_at: VecDeque<u64>,
}

impl Tracker {
    const fn new(now: u64) -> Self {
        Self {
            started_at: now,
            processing_since: None,
            batch_listing: false,
            batch_total: None,
            batch: Counters {
                described: 0,
                skipped: 0,
                blocked: 0,
                failed: 0,
            },
            monitor: Counters {
                described: 0,
                skipped: 0,
                blocked: 0,
                failed: 0,
            },
            running: Vec::new(),
            recent: VecDeque::new(),
            described_at: VecDeque::new(),
        }
    }

    fn start(&mut self, asset_id: Uuid, source: Source, thumbnail: Bytes, now: u64) {
        self.processing_since.get_or_insert(now);
        self.running.retain(|item| item.asset_id != asset_id);
        self.running.push(Running {
            asset_id,
            source,
            started_at: now,
            thumbnail,
        });
    }

    fn finish(&mut self, asset_id: Uuid, source: Source, outcome: Outcome, now: u64) {
        let running = self
            .running
            .iter()
            .position(|item| item.asset_id == asset_id)
            .map(|index| self.running.swap_remove(index));
        let (origin, started_at, thumbnail) = running.map_or_else(
            || (source, now, Bytes::new()),
            |item| (item.source, item.started_at, item.thumbnail),
        );

        match origin {
            Source::Batch => self.batch.record(&outcome),
            Source::Monitor => self.monitor.record(&outcome),
        }
        if matches!(outcome, Outcome::Described(_)) {
            self.described_at.push_back(now);
        }
        self.prune(now);

        // Skipped assets are not interesting to look at, and a restart skips thousands of them.
        if outcome != Outcome::Skipped {
            self.recent.push_front(Completed {
                asset_id,
                source: origin,
                started_at,
                finished_at: now,
                outcome,
                thumbnail,
            });
            self.recent.truncate(RECENT_CAPACITY);
        }
    }

    /// Starts measuring the throughput again, so a pause does not drag the rate down.
    fn restart_measure(&mut self, now: u64) {
        self.processing_since = Some(now);
        self.described_at.clear();
    }

    fn prune(&mut self, now: u64) {
        let oldest = now.saturating_sub(RATE_WINDOW_SECS);
        while self.described_at.front().is_some_and(|&time| time < oldest) {
            self.described_at.pop_front();
        }
    }

    /// Seconds of processing the throughput is measured over: since the first asset started
    /// (listing the library can take minutes and must not count), at most [`RATE_WINDOW_SECS`].
    fn rate_window(&self, now: u64) -> u64 {
        let since = self.processing_since.unwrap_or(now);
        now.saturating_sub(since).clamp(1, RATE_WINDOW_SECS)
    }

    /// Descriptions per hour over the last [`RATE_WINDOW_SECS`] of processing.
    fn rate_per_hour(&self, now: u64) -> u64 {
        let window = self.rate_window(now);
        let oldest = now.saturating_sub(window);
        let count = u64::try_from(
            self.described_at
                .iter()
                .filter(|&&time| time >= oldest)
                .count(),
        )
        .unwrap_or(u64::MAX);
        count.saturating_mul(3600).checked_div(window).unwrap_or(0)
    }

    fn thumbnail(&self, asset_id: Uuid) -> Option<Bytes> {
        self.running
            .iter()
            .find(|item| item.asset_id == asset_id)
            .map(|item| item.thumbnail.clone())
            .or_else(|| {
                self.recent
                    .iter()
                    .find(|item| item.asset_id == asset_id)
                    .map(|item| item.thumbnail.clone())
            })
            .filter(|bytes| !bytes.is_empty())
    }

    fn snapshot(&self, now: u64, immich_url: Option<&str>) -> Snapshot {
        let done = self.batch.done();
        let remaining = self.batch_total.map(|total| total.saturating_sub(done));
        let rate_per_hour = self.rate_per_hour(now);
        // Too early, the estimate swings wildly: wait for a few minutes of measurements.
        let measured_enough = self.rate_window(now) >= MIN_ETA_WINDOW_SECS;
        let eta_seconds = remaining.filter(|_| measured_enough).and_then(|left| {
            left.saturating_mul(3600)
                .checked_div(rate_per_hour)
                .filter(|_| left > 0)
        });
        Snapshot {
            now,
            paused: is_paused(),
            actions: crate::actions::view(),
            started_at: self.started_at,
            immich_url: immich_url.map(|url| url.trim_end_matches('/').to_owned()),
            batch: BatchSnapshot {
                listing: self.batch_listing,
                total: self.batch_total,
                done,
                remaining,
                counters: self.batch,
            },
            monitor: self.monitor,
            rate_per_hour,
            eta_seconds,
            running: self
                .running
                .iter()
                .map(|item| RunningSnapshot {
                    asset_id: item.asset_id,
                    source: item.source,
                    started_at: item.started_at,
                    has_thumbnail: !item.thumbnail.is_empty(),
                })
                .collect(),
            recent: self
                .recent
                .iter()
                .map(|item| FinishedSnapshot {
                    asset_id: item.asset_id,
                    source: item.source,
                    started_at: item.started_at,
                    finished_at: item.finished_at,
                    outcome: item.outcome.clone(),
                    has_thumbnail: !item.thumbnail.is_empty(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct BatchSnapshot {
    listing: bool,
    total: Option<u64>,
    done: u64,
    remaining: Option<u64>,
    #[serde(flatten)]
    counters: Counters,
}

#[derive(Serialize)]
struct RunningSnapshot {
    asset_id: Uuid,
    source: Source,
    started_at: u64,
    has_thumbnail: bool,
}

#[derive(Serialize)]
struct FinishedSnapshot {
    asset_id: Uuid,
    source: Source,
    started_at: u64,
    finished_at: u64,
    outcome: Outcome,
    has_thumbnail: bool,
}

#[derive(Serialize)]
struct Snapshot {
    now: u64,
    paused: bool,
    actions: crate::actions::State,
    started_at: u64,
    immich_url: Option<String>,
    batch: BatchSnapshot,
    monitor: Counters,
    rate_per_hour: u64,
    eta_seconds: Option<u64>,
    running: Vec<RunningSnapshot>,
    recent: Vec<FinishedSnapshot>,
}

static TRACKER: OnceLock<Mutex<Tracker>> = OnceLock::new();
static PAUSED: AtomicBool = AtomicBool::new(false);

/// Whether processing is paused from the status page.
#[must_use]
pub fn is_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

/// Pauses or resumes processing. Resuming restarts the throughput measurement.
pub fn set_paused(paused: bool) {
    let was_paused = PAUSED.swap(paused, Ordering::Relaxed);
    if was_paused && !paused {
        tracker().restart_measure(now_secs());
    }
    if was_paused != paused {
        info!(
            "Processing {} from the status page",
            if paused { "paused" } else { "resumed" }
        );
    }
}

/// Waits until processing is neither paused nor waiting for an erase to finish. Keeps the
/// health check green meanwhile: a paused process is not a hung one.
pub async fn wait_while_paused() {
    while is_paused() || crate::actions::is_erasing() {
        mark_activity();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits until processing may run (see [`wait_while_paused`]), then for a processing slot.
///
/// An erase that starts meanwhile wins: the slot is given back and the wait starts again, so
/// that no description is written while the erase is looking for AI blocks.
pub async fn acquire_slot() -> crate::settings::Slot {
    loop {
        wait_while_paused().await;
        let slot = crate::settings::acquire_slot().await;
        if !crate::actions::is_erasing() {
            return slot;
        }
        drop(slot);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn tracker() -> MutexGuard<'static, Tracker> {
    TRACKER
        .get_or_init(|| Mutex::new(Tracker::new(now_secs())))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Records that a pass over the library is fetching the list of assets (this can take
/// minutes); the counters of the previous pass are cleared.
pub fn set_batch_listing() {
    let mut state = tracker();
    state.batch_listing = true;
    state.batch_total = None;
    state.batch = Counters::default();
}

/// Records how many assets the initial pass over the library will go through.
pub fn set_batch_total(total: u64) {
    let mut state = tracker();
    state.batch_listing = false;
    state.batch_total = Some(total);
}

/// Records that an asset is being processed; `thumbnail` is shown on the status page.
pub fn asset_started(asset_id: Uuid, source: Source, thumbnail: Bytes) {
    tracker().start(asset_id, source, thumbnail, now_secs());
}

/// Records how the processing of an asset ended. `source` is used only if the asset was
/// never reported by [`asset_started`] (for example when its thumbnail could not be fetched).
pub fn asset_finished(asset_id: Uuid, source: Source, outcome: Outcome) {
    tracker().finish(asset_id, source, outcome, now_secs());
}

/// Returns the JSON document served at `/api/status`.
#[must_use]
pub fn snapshot_json(immich_url: Option<&str>) -> String {
    let snapshot = tracker().snapshot(now_secs(), immich_url);
    serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_owned())
}

/// Returns the thumbnail kept in memory for an asset that is running or recently finished.
#[must_use]
pub fn thumbnail(asset_id: Uuid) -> Option<Bytes> {
    tracker().thumbnail(asset_id)
}

fn image_content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        "image/webp"
    } else if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else {
        "image/jpeg"
    }
}

/// A response to one request: status line, content type and body.
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    /// Status line without the HTTP version, e.g. `200 OK`.
    pub status: &'static str,
    /// Value of the `Content-Type` header.
    pub content_type: &'static str,
    /// Value of the `Cache-Control` header.
    pub cache_control: &'static str,
    /// Response body.
    pub body: Bytes,
}

/// Routes a request (request line and headers) to the page, the JSON snapshot, a thumbnail,
/// or the pause and resume actions.
///
/// `POST /api/pause` and `POST /api/resume` require `Content-Type: application/json`: a
/// cross-site form cannot send it, and a cross-site script would need a CORS preflight that
/// this server never grants.
#[must_use]
pub fn route(request: &str, immich_url: Option<&str>) -> Response {
    let mut lines = request.lines();
    let mut parts = lines.next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    let not_found = Response {
        status: "404 Not Found",
        content_type: "text/plain; charset=utf-8",
        cache_control: "no-store",
        body: Bytes::from_static(b"Not found"),
    };
    let json_status = || Response {
        status: "200 OK",
        content_type: "application/json",
        cache_control: "no-store",
        body: Bytes::from(snapshot_json(immich_url)),
    };
    if method == "POST" {
        if !matches!(
            path,
            "/api/pause"
                | "/api/resume"
                | "/api/settings"
                | "/api/settings/reset"
                | "/api/actions/new-pass"
                | "/api/actions/erase-ai"
                | "/api/try"
                | "/api/random-asset"
        ) {
            return not_found;
        }
        let sends_json = lines
            .by_ref()
            .take_while(|line| !line.is_empty())
            .any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.trim().eq_ignore_ascii_case("content-type")
                        && value.trim().starts_with("application/json")
                })
            });
        if !sends_json {
            return Response {
                status: "415 Unsupported Media Type",
                content_type: "text/plain; charset=utf-8",
                cache_control: "no-store",
                body: Bytes::from_static(b"Content-Type: application/json required"),
            };
        }
        let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        return match path {
            "/api/pause" => {
                set_paused(true);
                json_status()
            }
            "/api/resume" => {
                set_paused(false);
                json_status()
            }
            "/api/settings/reset" => settings_response(settings::reset()),
            "/api/actions/new-pass" => {
                action_response(crate::actions::request_new_pass(), immich_url)
            }
            "/api/actions/erase-ai" => action_response(crate::actions::start_erase(), immich_url),
            "/api/settings" => settings_response(
                serde_json::from_str::<Tunables>(body)
                    .map_err(|err| format!("Invalid settings: {err}"))
                    .and_then(|tunables| settings::update(&tunables)),
            ),
            // `/api/try` and `/api/random-asset` are answered asynchronously in `serve`.
            _ => not_found,
        };
    }
    if method != "GET" {
        return Response {
            status: "405 Method Not Allowed",
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            body: Bytes::from_static(b"Method not allowed"),
        };
    }
    match path {
        "/" | "/index.html" => Response {
            status: "200 OK",
            content_type: "text/html; charset=utf-8",
            cache_control: "no-store",
            body: Bytes::from_static(PAGE.as_bytes()),
        },
        "/api/status" => json_status(),
        "/api/settings" => settings_response(Ok(())),
        "/api/log" => json_response(&crate::journal::lines()),
        _ => path
            .strip_prefix("/thumbnail/")
            .and_then(|id| Uuid::parse_str(id).ok())
            .and_then(thumbnail)
            .map_or(not_found, |bytes| Response {
                status: "200 OK",
                content_type: image_content_type(&bytes),
                // An asset's thumbnail does not change while it is listed.
                cache_control: "private, max-age=3600",
                body: bytes,
            }),
    }
}

fn action_response(result: Result<(), String>, immich_url: Option<&str>) -> Response {
    match result {
        Ok(()) => Response {
            status: "200 OK",
            content_type: "application/json",
            cache_control: "no-store",
            body: Bytes::from(snapshot_json(immich_url)),
        },
        Err(message) => Response {
            status: "409 Conflict",
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            body: Bytes::from(message),
        },
    }
}

fn settings_response(result: Result<(), String>) -> Response {
    match result {
        Ok(()) => Response {
            status: "200 OK",
            content_type: "application/json",
            cache_control: "no-store",
            body: Bytes::from(settings::view_json()),
        },
        Err(message) => Response {
            status: "400 Bad Request",
            content_type: "text/plain; charset=utf-8",
            cache_control: "no-store",
            body: Bytes::from(message),
        },
    }
}

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Reads one request: headers, then as many body bytes as `Content-Length` announces.
async fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buf).await.ok()?;
        data.extend_from_slice(buf.get(..read)?);
        if let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let expected = end
                .saturating_add(4)
                .saturating_add(content_length(data.get(..end)?));
            if data.len() >= expected {
                break;
            }
        }
        if read == 0 || data.len() > MAX_REQUEST_BYTES {
            return None;
        }
    }
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// A prompt to try on one asset, with the settings being edited.
#[derive(serde::Deserialize)]
struct TryRequest {
    /// Asset ID, or any text containing it (an Immich link).
    asset: String,
    settings: Tunables,
}

#[derive(Serialize)]
struct TryResult {
    asset_id: Uuid,
    description: String,
    prompt: String,
    seconds: f64,
    thumbnail: String,
}

/// Finds the first UUID in a text, such as an Immich link to a photo.
#[must_use]
pub fn find_asset_id(text: &str) -> Option<Uuid> {
    text.split(|character: char| !(character.is_ascii_hexdigit() || character == '-'))
        .find_map(|part| Uuid::parse_str(part).ok())
}

fn text_response(status: &'static str, message: String) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8",
        cache_control: "no-store",
        body: Bytes::from(message),
    }
}

fn json_response<T: Serialize>(value: &T) -> Response {
    Response {
        status: "200 OK",
        content_type: "application/json",
        cache_control: "no-store",
        body: Bytes::from(serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())),
    }
}

/// Describes one asset with the settings being edited, without writing anything to Immich.
async fn try_response(body: &str) -> Response {
    let request: TryRequest = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(err) => return text_response("400 Bad Request", format!("Invalid request: {err}")),
    };
    if let Err(message) = request.settings.validate() {
        return text_response("400 Bad Request", message);
    }
    let Some(asset_id) = find_asset_id(&request.asset) else {
        return text_response(
            "400 Bad Request",
            "No asset ID found (paste an Immich photo link or ID)".to_owned(),
        );
    };
    let (Some(api), Some(host_manager)) = (crate::actions::api(), HOST_MANAGER.get()) else {
        return text_response("503 Service Unavailable", "Not ready yet".to_owned());
    };
    let tunables = request.settings;
    let thumbnail = match api
        .get_thumbnail_bytes(&asset_id, tunables.thumbnail_size)
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => return text_response("502 Bad Gateway", err.user_message()),
    };
    let context = crate::config::ProcessingContext::new(
        &api,
        &tunables.prompt,
        host_manager,
        tunables.overwrite_policy,
        tunables.enrich_prompt,
        false,
        false,
    );
    let prompt = crate::prompt_enricher::enrich_prompt_if_needed(&context, &asset_id)
        .await
        .unwrap_or_else(|| tunables.prompt.clone());
    let options = crate::host_manager::RequestOptions {
        model_name: tunables.model_name.clone(),
        reasoning_effort: tunables.reasoning_effort.clone(),
        timeout: tunables.timeout,
        max_retries: std::num::NonZeroU32::new(1),
        retry_delay: Duration::from_secs(0),
        max_image_size: tunables.max_image_size,
    };
    let started = std::time::Instant::now();
    match host_manager
        .analyze_image_with(thumbnail.clone(), &prompt, asset_id, &options)
        .await
    {
        Ok(analysis) => json_response(&TryResult {
            asset_id,
            description: analysis.description,
            prompt,
            seconds: started.elapsed().as_secs_f64(),
            thumbnail: format!(
                "data:{};base64,{}",
                image_content_type(&thumbnail),
                STANDARD.encode(&thumbnail)
            ),
        }),
        Err(err) => text_response("502 Bad Gateway", err.user_message()),
    }
}

async fn random_response() -> Response {
    let Some(api) = crate::actions::api() else {
        return text_response("503 Service Unavailable", "Not ready yet".to_owned());
    };
    match api.random_asset().await {
        Ok(Some(asset_id)) => json_response(&asset_id),
        Ok(None) => text_response("404 Not Found", "No asset found".to_owned()),
        Err(err) => text_response("502 Bad Gateway", err.user_message()),
    }
}

/// Assets shown per page of the history.
const HISTORY_PAGE_SIZE: usize = 50;

#[derive(Serialize)]
struct HistoryItem {
    asset_id: String,
    file_name: Option<String>,
    date: Option<String>,
    description: String,
}

#[derive(Serialize)]
struct HistoryPage {
    page: usize,
    has_more: bool,
    items: Vec<HistoryItem>,
}

/// The text of the AI block of a description (what the model wrote), if it has one.
fn ai_text(description: &str) -> Option<String> {
    let block = crate::utils::get_ai_block_pattern().find(description)?;
    Some(
        block
            .as_str()
            .trim_start_matches("[AI]")
            .trim_end_matches("[/AI]")
            .trim()
            .to_owned(),
    )
}

/// One page of AI descriptions from Immich, optionally only those containing `query`.
async fn history_response(query_string: &str) -> Response {
    let Some(api) = crate::actions::api() else {
        return text_response("503 Service Unavailable", "Not ready yet".to_owned());
    };
    let mut page: usize = 1;
    let mut query = String::new();
    for (key, value) in url::form_urlencoded::parse(query_string.as_bytes()) {
        match key.as_ref() {
            "page" => page = value.parse().unwrap_or(1).max(1),
            "q" => value.trim().clone_into(&mut query),
            _ => {}
        }
    }
    let search = if query.is_empty() {
        "[AI]"
    } else {
        query.as_str()
    };
    match api.description_page(search, page, HISTORY_PAGE_SIZE).await {
        Ok((assets, has_more)) => {
            let mut items: Vec<HistoryItem> = assets
                .into_iter()
                .filter_map(|asset| {
                    let description = ai_text(asset.exif_info?.description.as_deref()?)?;
                    Some(HistoryItem {
                        asset_id: asset.id,
                        file_name: asset.original_file_name,
                        date: asset.file_created_at,
                        description,
                    })
                })
                .collect();
            items.sort_by(|left, right| right.date.cmp(&left.date));
            json_response(&HistoryPage {
                page,
                has_more,
                items,
            })
        }
        Err(err) => text_response("502 Bad Gateway", err.user_message()),
    }
}

/// A thumbnail kept in memory, or else the small rendition fetched from Immich.
async fn thumbnail_response(path: &str) -> Response {
    let Some(asset_id) = path.strip_prefix("/thumbnail/").and_then(find_asset_id) else {
        return text_response("404 Not Found", "Not found".to_owned());
    };
    let bytes = if let Some(bytes) = thumbnail(asset_id) {
        bytes
    } else {
        let Some(api) = crate::actions::api() else {
            return text_response("503 Service Unavailable", "Not ready yet".to_owned());
        };
        match api
            .get_thumbnail_bytes(&asset_id, crate::args::ThumbnailSize::Thumbnail)
            .await
        {
            Ok(bytes) => bytes,
            Err(err) => return text_response("502 Bad Gateway", err.user_message()),
        }
    };
    Response {
        status: "200 OK",
        content_type: image_content_type(&bytes),
        cache_control: "private, max-age=3600",
        body: bytes,
    }
}

async fn models_response() -> Response {
    let models = match HOST_MANAGER.get() {
        Some(host_manager) => host_manager.available_models().await,
        None => Vec::new(),
    };
    Response {
        status: "200 OK",
        content_type: "application/json",
        cache_control: "no-store",
        body: Bytes::from(serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_owned())),
    }
}

/// How the status page is served.
#[derive(Clone, Debug)]
pub struct PageConfig {
    /// Address to listen on.
    pub bind: String,
    /// Port to listen on; 0 disables the page.
    pub port: u16,
    /// Immich URL, for the "Open in Immich" links.
    pub immich_url: Option<String>,
    /// User name expected when a password is set.
    pub user: String,
    /// Password for HTTP Basic authentication; `None` leaves the page open.
    pub password: Option<String>,
}

/// Compares two byte strings in a time that does not depend on where they differ.
fn same_bytes(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |diff, (left_byte, right_byte)| {
                diff | (left_byte ^ right_byte)
            })
            == 0
}

/// Whether the request carries the expected HTTP Basic credentials (always true without a
/// password).
#[must_use]
pub fn authorized(request: &str, user: &str, password: Option<&str>) -> bool {
    let Some(secret) = password else {
        return true;
    };
    let expected = format!("{user}:{secret}");
    request
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
        .filter_map(|(_, value)| {
            let (scheme, encoded) = value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("basic")
                .then(|| STANDARD.decode(encoded.trim()).ok())
                .flatten()
        })
        .any(|decoded| same_bytes(&decoded, expected.as_bytes()))
}

async fn serve(mut stream: TcpStream, config: Arc<PageConfig>) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    if !authorized(&request, &config.user, config.password.as_deref()) {
        let _: std::io::Result<()> = stream
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"immich-analyze\", charset=\"UTF-8\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }
    let sends_json = request
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("content-type")
                && value.trim().starts_with("application/json")
        });
    let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default();
    let (path, query_string) = target.split_once('?').unwrap_or((target, ""));
    let is_get = request.starts_with("GET ");
    let response = if is_get && path == "/api/models" {
        models_response().await
    } else if is_get && path == "/api/history" {
        history_response(query_string).await
    } else if is_get && path.starts_with("/thumbnail/") {
        thumbnail_response(path).await
    } else if request.starts_with("POST /api/try ") && sends_json {
        try_response(body).await
    } else if request.starts_with("POST /api/random-asset ") && sends_json {
        random_response().await
    } else {
        route(&request, config.immich_url.as_deref())
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nConnection: close\r\n\r\n",
        response.status,
        response.content_type,
        response.body.len(),
        response.cache_control
    );
    if stream.write_all(head.as_bytes()).await.is_ok() {
        let _: std::io::Result<()> = stream.write_all(&response.body).await;
    }
}

/// Starts the status page server. Does nothing when the port is 0.
///
/// Without a password, the page has no authentication and shows thumbnails and descriptions:
/// keep the default `127.0.0.1` bind address, set a password, or put it behind an
/// authenticating reverse proxy.
pub async fn start_status_server(config: PageConfig) {
    if config.port == 0 {
        return;
    }
    // Start the clock now, so the throughput is measured from startup.
    drop(tracker());

    let listener = match TcpListener::bind((config.bind.as_str(), config.port)).await {
        Ok(listener) => listener,
        Err(err) => {
            warn!(
                "Failed to start status page on {}:{}: {err}",
                config.bind, config.port
            );
            return;
        }
    };
    info!(
        "Status page listening on http://{}:{}/ ({})",
        config.bind,
        config.port,
        if config.password.is_some() {
            "password protected"
        } else {
            "no password"
        }
    );
    if config.password.is_none()
        && !matches!(config.bind.as_str(), "127.0.0.1" | "::1" | "localhost")
    {
        warn!(
            "The status page listens on {} without a password: anyone who can reach it can see your thumbnails and change the settings",
            config.bind
        );
    }

    let shared = Arc::new(config);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, Arc::clone(&shared)));
            }
            Err(err) => error!("Status page accept error: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Outcome, RECENT_CAPACITY, Source, Tracker, authorized, find_asset_id, is_paused, route,
    };
    use bytes::Bytes;
    use uuid::Uuid;

    fn id(value: u128) -> Uuid {
        Uuid::from_u128(value)
    }

    #[test]
    fn finished_assets_leave_the_running_list_and_keep_their_thumbnail() {
        let mut tracker = Tracker::new(1_000);
        tracker.start(id(1), Source::Batch, Bytes::from_static(b"jpeg"), 1_000);
        tracker.finish(
            id(1),
            Source::Batch,
            Outcome::Described("A cat".to_owned()),
            1_010,
        );

        assert!(tracker.running.is_empty());
        assert_eq!(tracker.batch.described, 1);
        assert_eq!(tracker.thumbnail(id(1)), Some(Bytes::from_static(b"jpeg")));
    }

    #[test]
    fn skipped_assets_are_counted_but_not_listed() {
        let mut tracker = Tracker::new(1_000);
        tracker.start(id(1), Source::Batch, Bytes::from_static(b"jpeg"), 1_000);
        tracker.finish(id(1), Source::Batch, Outcome::Skipped, 1_001);

        assert_eq!(tracker.batch.skipped, 1);
        assert!(tracker.recent.is_empty());
        assert_eq!(tracker.thumbnail(id(1)), None);
    }

    #[test]
    fn recent_list_is_capped() {
        let mut tracker = Tracker::new(0);
        for value in 0..20 {
            tracker.finish(
                id(value),
                Source::Monitor,
                Outcome::Failed("x".to_owned()),
                5,
            );
        }

        assert_eq!(tracker.recent.len(), RECENT_CAPACITY);
        assert_eq!(tracker.monitor.failed, 20);
    }

    #[test]
    fn rate_and_eta_follow_the_last_hour() {
        let mut tracker = Tracker::new(0);
        tracker.processing_since = Some(0);
        tracker.batch_total = Some(110);
        // 10 descriptions in the first hour, then 10 more in the second one.
        for value in 0..20_u64 {
            let at = value.saturating_mul(360);
            tracker.finish(
                id(u128::from(value)),
                Source::Batch,
                Outcome::Described(String::new()),
                at,
            );
        }
        let snapshot = tracker.snapshot(7_200, None);

        assert_eq!(snapshot.rate_per_hour, 10);
        assert_eq!(snapshot.batch.remaining, Some(90));
        assert_eq!(snapshot.eta_seconds, Some(32_400));
    }

    #[test]
    fn rate_ignores_the_time_spent_listing_and_eta_waits_for_enough_data() {
        // Five minutes listing the library, then four descriptions in the first minute.
        let mut tracker = Tracker::new(0);
        tracker.batch_total = Some(1_000);
        for value in 0..4_u64 {
            tracker.start(id(u128::from(value)), Source::Batch, Bytes::new(), 300);
            tracker.finish(
                id(u128::from(value)),
                Source::Batch,
                Outcome::Described(String::new()),
                360,
            );
        }
        let early = tracker.snapshot(360, None);
        assert_eq!(early.rate_per_hour, 240);
        assert_eq!(early.eta_seconds, None);

        let later = tracker.snapshot(900, None);
        assert_eq!(later.rate_per_hour, 24);
        assert!(later.eta_seconds.is_some());
    }

    #[test]
    fn pause_and_resume_need_a_json_request() {
        let form = route("POST /api/pause HTTP/1.1\r\nHost: x\r\n\r\n", None);
        assert_eq!(form.status, "415 Unsupported Media Type");
        assert!(!is_paused());

        let pause = route(
            "POST /api/pause HTTP/1.1\r\ncontent-type: application/json\r\n\r\n{}",
            None,
        );
        assert_eq!(pause.status, "200 OK");
        assert!(is_paused());

        let resume = route(
            "POST /api/resume HTTP/1.1\r\nContent-Type: application/json\r\n\r\n{}",
            None,
        );
        assert_eq!(resume.status, "200 OK");
        assert!(!is_paused());
    }

    #[test]
    fn basic_authentication_is_checked_only_with_a_password() {
        let open = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(authorized(open, "admin", None));
        assert!(!authorized(open, "admin", Some("secret")));

        // "admin:secret" and "admin:wrong" in base64.
        let good = "GET / HTTP/1.1\r\nAuthorization: Basic YWRtaW46c2VjcmV0\r\n\r\n";
        let bad = "GET / HTTP/1.1\r\nauthorization: basic YWRtaW46d3Jvbmc=\r\n\r\n";
        assert!(authorized(good, "admin", Some("secret")));
        assert!(!authorized(bad, "admin", Some("secret")));
        assert!(!authorized(good, "other", Some("secret")));
    }

    #[test]
    fn asset_id_is_found_in_an_immich_link() {
        let id = "8d9a8710-7da2-4f62-90fc-ccb91b04d101";
        assert_eq!(
            find_asset_id(&format!("https://immich.example.com/photos/{id}?x=1")),
            Some(Uuid::parse_str(id).expect("valid UUID"))
        );
        assert_eq!(
            find_asset_id(id).map(|found| found.to_string()),
            Some(id.to_owned())
        );
        assert_eq!(find_asset_id("no id here"), None);
    }
}
