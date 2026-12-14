use log::{error, info, warn};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const ACTIVITY_TIMEOUT_SECS: u64 = 120;

/// Maximum time a long wait sleeps without reporting health activity.
///
/// Kept below `ACTIVITY_TIMEOUT_SECS` so `/health` stays at `200 OK` during
/// a long wait even when the caller's interval is configured larger.
const WAIT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(ACTIVITY_TIMEOUT_SECS / 4);

static LAST_ACTIVITY: OnceLock<AtomicU64> = OnceLock::new();
static API_READY: AtomicBool = AtomicBool::new(false);

fn timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn get_tracker() -> &'static AtomicU64 {
    LAST_ACTIVITY.get_or_init(|| AtomicU64::new(timestamp_secs()))
}

/// Notify the health server that the application is making progress.
/// Call this periodically from main processing loops (monitor, batch).
pub fn mark_activity() {
    get_tracker().store(timestamp_secs(), Ordering::Relaxed);
}

/// Sleeps for `duration`, reporting health activity at least every
/// `WAIT_HEARTBEAT_INTERVAL`.
///
/// Chunking keeps `/health` reporting `200 OK` during long waits even when the
/// caller's interval exceeds the health activity timeout.
pub async fn sleep_with_activity(duration: Duration) {
    let mut remaining = duration;
    while !remaining.is_zero() {
        let chunk = remaining.min(WAIT_HEARTBEAT_INTERVAL);
        tokio::time::sleep(chunk).await;
        remaining = remaining.saturating_sub(chunk);
        mark_activity();
    }
}

/// Mark the on-demand API listener as ready.
///
/// Called once after the API server binds. From then on the health check reports `200 OK`.
pub fn mark_api_ready() {
    API_READY.store(true, Ordering::Relaxed);
}

/// Mark the on-demand API listener as not ready.
///
/// Called when the API server stops unexpectedly so the health check no longer
/// reports `200 OK` for a listener that is not serving requests.
pub fn mark_api_not_ready() {
    API_READY.store(false, Ordering::Relaxed);
}

/// Start a lightweight health check HTTP server.
///
/// Responds with:
/// - `200 OK` if API mode has signalled readiness, or the app has shown activity within `ACTIVITY_TIMEOUT_SECS`
/// - `503 Service Unavailable` if the app appears hung (no recent activity)
///
/// Runs as a background task — if the port is already in use, logs a warning and exits silently.
pub async fn start_health_server(port: u16) {
    if port == 0 {
        return;
    }

    // Initialize the tracker so there's a valid baseline
    get_tracker();

    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(err) => {
            warn!("Failed to start health server on {addr}: {err}");
            return;
        }
    };
    info!("Health server listening on {addr}");

    loop {
        match listener.accept().await {
            Ok((mut stream, _)) => {
                tokio::spawn(async move {
                    let mut buf = [0_u8; 512];
                    if let Ok(n) = stream.read(&mut buf).await {
                        let request_data = buf.get(..n).unwrap_or(&[]);
                        let request = String::from_utf8_lossy(request_data);

                        let now = timestamp_secs();
                        let last_activity = get_tracker().load(Ordering::Relaxed);
                        let is_healthy = API_READY.load(Ordering::Relaxed)
                            || now.saturating_sub(last_activity) < ACTIVITY_TIMEOUT_SECS;

                        let response = if request.starts_with("GET /health") && is_healthy {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nOK"
                        } else if request.starts_with("GET /health") {
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n"
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        };
                        let _: std::io::Result<()> = stream.write_all(response.as_bytes()).await;
                    }
                });
            }
            Err(err) => {
                error!("Health server accept error: {err}");
            }
        }
    }
}
