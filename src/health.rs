use log::{error, info, warn};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

/// Shortest time without activity after which the health endpoint reports unhealthy.
const MIN_STALE_SECS: u64 = 120;

/// Extra time allowed on top of one AI request before the process counts as hung.
const STALE_MARGIN_SECS: u64 = 60;

/// Longest a deliberate wait goes without marking activity, see [`sleep_with_heartbeat`].
const HEARTBEAT: Duration = Duration::from_secs(30);

static LAST_ACTIVITY: OnceLock<AtomicU64> = OnceLock::new();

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

/// Sleeps for `duration`, marking activity at least every 30 s, for waits that are deliberate
/// (retry backoff) rather than a sign of a hang.
pub async fn sleep_with_heartbeat(duration: Duration) {
    let mut remaining = duration;
    while !remaining.is_zero() {
        let step = remaining.min(HEARTBEAT);
        tokio::time::sleep(step).await;
        mark_activity();
        remaining = remaining.saturating_sub(step);
    }
}

/// How long the process may go without activity before the health endpoint reports
/// unhealthy: one full AI request (`ai_timeout_secs`) plus a margin, but at least 120 s.
///
/// Activity is marked when an AI request starts and ends, during backoff waits, while every
/// host is paused by its circuit breaker, and on every monitor poll, so the longest silent
/// stretch is a single request.
#[must_use]
pub const fn stale_after(ai_timeout_secs: u64) -> u64 {
    let request = ai_timeout_secs.saturating_add(STALE_MARGIN_SECS);
    if request > MIN_STALE_SECS {
        request
    } else {
        MIN_STALE_SECS
    }
}

/// Start a lightweight health check HTTP server.
///
/// Responds with:
/// - `200 OK` if the app has shown activity within `stale_after_secs`
/// - `503 Service Unavailable` if the app appears hung (no recent activity)
///
/// Runs as a background task — if the port is already in use, logs a warning and exits silently.
pub async fn start_health_server(port: u16, stale_after_secs: u64) {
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
                        let is_healthy = now.saturating_sub(last_activity) < stale_after_secs;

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
