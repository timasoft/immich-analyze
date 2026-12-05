//! Per-host circuit breakers for AI service requests.
//!
//! Each configured host has a small state machine:
//!
//! ```text
//!            fault × threshold                cooldown elapsed
//!  Closed ─────────────────────────▶ Open ─────────────────────▶ HalfOpen (one probe)
//!    ▲  │ 429 (pause, no trip)        ▲                             │      │
//!    │  └────────────────────────────▶│◀──── probe fault / 429 ─────┘      │
//!    └──────────────────────────────────────── probe success ──────────────┘
//! ```
//!
//! * **Faults** (5xx, timeouts, connection errors) count toward the trip threshold. Each trip
//!   doubles the cooldown (`base × 2^(trips-1)`, capped, plus up to 10 % jitter) until a probe
//!   succeeds.
//! * **Rate limits** (HTTP 429) never count toward the threshold: they pause the host for the
//!   server's `Retry-After` value or, without one, an exponential rate-limit backoff.
//! * After any pause, exactly **one probe** request is let through. Other callers wait on
//!   [`CircuitBreakers::notified`] instead of all hitting the host at once.
//!
//! Results are tied to the breaker *generation* in which a request was admitted, so a late
//! answer from a request sent before a state change cannot reopen or close the breaker.

use log::{info, warn};
use std::{
    collections::HashMap,
    hash::{BuildHasher as _, Hasher as _, RandomState},
    num::NonZeroU32,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Notify, futures::Notified};

/// Upper bound on the jitter added to a trip cooldown, as a fraction (1/10 = 10 %).
const JITTER_DIVISOR: u32 = 10;

/// Tuning for [`CircuitBreakers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerConfig {
    /// Consecutive faults that open a closed breaker.
    pub failure_threshold: NonZeroU32,
    /// Cooldown after the first trip; doubles on every further trip.
    pub base_cooldown: Duration,
    /// Ceiling for trip cooldowns, rate-limit pauses and `Retry-After` values.
    pub max_cooldown: Duration,
    /// First pause after a 429 without `Retry-After`; doubles on consecutive 429s.
    pub rate_limit_backoff: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: NonZeroU32::new(3).unwrap_or(NonZeroU32::MIN),
            base_cooldown: Duration::from_mins(1),
            max_cooldown: Duration::from_mins(10),
            rate_limit_backoff: Duration::from_secs(5),
        }
    }
}

/// How a request failed, from the breaker's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// HTTP 429: the host is healthy but asked us to slow down.
    RateLimited { retry_after: Option<Duration> },
    /// 5xx, timeout or connection error: the host may be broken.
    Fault,
}

/// Public view of a host's breaker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

/// Why a host could not be admitted right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// Breaker open until the given instant.
    Until(Instant),
    /// Half-open with its single probe already in flight.
    ProbeInFlight,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Closed,
    Open { until: Instant },
    HalfOpen { probe_in_flight: bool },
}

#[derive(Debug, Clone, Copy)]
struct HostState {
    phase: Phase,
    consecutive_failures: u32,
    trips: u32,
    rate_limit_streak: u32,
    generation: u64,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            phase: Phase::Closed,
            consecutive_failures: 0,
            trips: 0,
            rate_limit_streak: 0,
            generation: 0,
        }
    }
}

#[derive(Debug)]
struct Inner {
    config: BreakerConfig,
    hosts: Mutex<HashMap<String, HostState>>,
    notify: Notify,
}

/// Shared set of per-host breakers. Cloning is cheap and every clone sees the same state.
#[derive(Debug, Clone)]
pub struct CircuitBreakers {
    inner: Arc<Inner>,
}

impl CircuitBreakers {
    #[must_use]
    pub fn new(config: BreakerConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                hosts: Mutex::new(HashMap::new()),
                notify: Notify::new(),
            }),
        }
    }

    #[must_use]
    pub fn config(&self) -> BreakerConfig {
        self.inner.config
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HostState>> {
        self.inner
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns a future that resolves on the next state change that could unblock a waiter
    /// (probe finished, breaker closed). Create it *before* calling [`Self::try_acquire`] and
    /// call `enable()` on it so a change between the check and the wait is not missed.
    pub fn notified(&self) -> Notified<'_> {
        self.inner.notify.notified()
    }

    /// Current state of `host`'s breaker. An open breaker whose cooldown has elapsed is
    /// reported as half-open, since the next request will be its probe.
    #[must_use]
    pub fn state(&self, host: &str) -> BreakerState {
        let now = Instant::now();
        let phase = self.lock().get(host).map(|state| state.phase);
        match phase {
            None | Some(Phase::Closed) => BreakerState::Closed,
            Some(Phase::Open { until }) if until > now => BreakerState::Open,
            Some(Phase::Open { .. } | Phase::HalfOpen { .. }) => BreakerState::HalfOpen,
        }
    }

    /// Admits one request to `host`, or reports why it is blocked.
    ///
    /// # Errors
    /// Returns [`Blocked::Until`] while the breaker is open and [`Blocked::ProbeInFlight`]
    /// while another caller holds the half-open probe.
    pub fn try_acquire(&self, host: &str) -> Result<Lease, Blocked> {
        let now = Instant::now();
        let mut hosts = self.lock();
        let state = hosts.entry(host.to_owned()).or_default();
        let probe = match state.phase {
            Phase::Closed => false,
            Phase::Open { until } if until > now => return Err(Blocked::Until(until)),
            Phase::Open { .. }
            | Phase::HalfOpen {
                probe_in_flight: false,
            } => {
                state.phase = Phase::HalfOpen {
                    probe_in_flight: true,
                };
                info!("Circuit breaker for {host} is half-open, sending one probe request");
                true
            }
            Phase::HalfOpen {
                probe_in_flight: true,
            } => return Err(Blocked::ProbeInFlight),
        };
        let generation = state.generation;
        drop(hosts);
        Ok(Lease {
            breakers: self.clone(),
            host: host.to_owned(),
            generation,
            probe,
            resolved: false,
        })
    }

    /// Opens `host`'s breaker as if it had just reached the fault threshold. Used when a
    /// failure is detected outside a leased request (e.g. the startup model check).
    pub fn trip(&self, host: &str) {
        let mut hosts = self.lock();
        let state = hosts.entry(host.to_owned()).or_default();
        self.open_for_fault(host, state);
        drop(hosts);
        self.inner.notify.notify_waiters();
    }

    /// Cooldown after trip number `trips` (1-based), before jitter.
    #[must_use]
    pub fn trip_cooldown(&self, trips: u32) -> Duration {
        exponential(
            self.inner.config.base_cooldown,
            trips,
            self.inner.config.max_cooldown,
        )
    }

    fn open_for_fault(&self, host: &str, state: &mut HostState) {
        state.trips = state.trips.saturating_add(1);
        state.consecutive_failures = 0;
        let base = self.trip_cooldown(state.trips);
        let cooldown = base
            .saturating_add(jitter(base))
            .min(self.inner.config.max_cooldown);
        state.phase = Phase::Open {
            until: Instant::now()
                .checked_add(cooldown)
                .unwrap_or_else(Instant::now),
        };
        state.generation = state.generation.wrapping_add(1);
        warn!(
            "Circuit breaker for {host} opened (trip {}), pausing requests for {}s",
            state.trips,
            cooldown.as_secs()
        );
    }

    fn pause_for_rate_limit(
        &self,
        host: &str,
        state: &mut HostState,
        retry_after: Option<Duration>,
    ) {
        let config = self.inner.config;
        state.rate_limit_streak = state.rate_limit_streak.saturating_add(1);
        let pause = retry_after.map_or_else(
            || {
                exponential(
                    config.rate_limit_backoff,
                    state.rate_limit_streak,
                    config.max_cooldown,
                )
            },
            |requested| requested.min(config.max_cooldown),
        );
        state.phase = Phase::Open {
            until: Instant::now()
                .checked_add(pause)
                .unwrap_or_else(Instant::now),
        };
        state.generation = state.generation.wrapping_add(1);
        match retry_after {
            Some(requested) => info!(
                "{host} rate limited (429, Retry-After {}s), pausing requests for {}s",
                requested.as_secs(),
                pause.as_secs()
            ),
            None => info!(
                "{host} rate limited (429), pausing requests for {}s (consecutive 429s: {})",
                pause.as_secs(),
                state.rate_limit_streak
            ),
        }
    }

    fn resolve(&self, lease: &Lease, outcome: Option<Result<(), Failure>>) {
        let mut hosts = self.lock();
        let Some(state) = hosts.get_mut(&lease.host) else {
            return;
        };
        if state.generation != lease.generation {
            // Admitted before the last state change: its result says nothing about now.
            return;
        }
        let mut wake = false;
        match (outcome, lease.probe) {
            (None, true) => {
                // Probe abandoned without a verdict: let the next caller probe instead.
                state.phase = Phase::HalfOpen {
                    probe_in_flight: false,
                };
                wake = true;
            }
            (None, false) => {}
            (Some(Ok(())), probe) => {
                if probe || state.trips > 0 || state.rate_limit_streak > 0 {
                    info!(
                        "Circuit breaker for {} closed, host is healthy again",
                        lease.host
                    );
                }
                if probe {
                    state.generation = state.generation.wrapping_add(1);
                    wake = true;
                }
                state.phase = Phase::Closed;
                state.consecutive_failures = 0;
                state.trips = 0;
                state.rate_limit_streak = 0;
            }
            (Some(Err(Failure::RateLimited { retry_after })), _) => {
                self.pause_for_rate_limit(&lease.host, state, retry_after);
                wake = true;
            }
            (Some(Err(Failure::Fault)), true) => {
                self.open_for_fault(&lease.host, state);
                wake = true;
            }
            (Some(Err(Failure::Fault)), false) => {
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                if state.consecutive_failures >= self.inner.config.failure_threshold.get() {
                    self.open_for_fault(&lease.host, state);
                    wake = true;
                } else {
                    warn!(
                        "{} failed ({}/{} consecutive failures before the circuit opens)",
                        lease.host, state.consecutive_failures, self.inner.config.failure_threshold
                    );
                }
            }
        }
        drop(hosts);
        if wake {
            self.inner.notify.notify_waiters();
        }
    }
}

/// Permission to send one request to a host. Report the outcome with [`Lease::succeed`] or
/// [`Lease::fail`]; dropping it unresolved records nothing (and frees a held probe slot).
#[derive(Debug)]
pub struct Lease {
    breakers: CircuitBreakers,
    host: String,
    generation: u64,
    probe: bool,
    resolved: bool,
}

impl Lease {
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// `true` when this request is the single probe of a half-open breaker.
    #[must_use]
    pub const fn is_probe(&self) -> bool {
        self.probe
    }

    pub fn succeed(mut self) {
        self.resolved = true;
        self.breakers.resolve(&self, Some(Ok(())));
    }

    pub fn fail(mut self, failure: Failure) {
        self.resolved = true;
        self.breakers.resolve(&self, Some(Err(failure)));
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.resolved {
            self.breakers.resolve(self, None);
        }
    }
}

/// `base × 2^(step-1)`, capped at `cap`. `step` 0 is treated as 1.
#[must_use]
pub fn exponential(base: Duration, step: u32, cap: Duration) -> Duration {
    let factor = 2_u32.saturating_pow(step.saturating_sub(1).min(31));
    base.saturating_mul(factor).min(cap)
}

/// Random duration in `[0, base / 10]`, without pulling in a RNG crate.
#[must_use]
pub fn jitter(base: Duration) -> Duration {
    let ceiling = base.checked_div(JITTER_DIVISOR).unwrap_or(Duration::ZERO);
    let ceiling_nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
    if ceiling_nanos == 0 {
        return Duration::ZERO;
    }
    let random = RandomState::new().build_hasher().finish();
    Duration::from_nanos(
        random
            .checked_rem(ceiling_nanos.saturating_add(1))
            .unwrap_or(0),
    )
}

/// Parses an HTTP `Retry-After` value: either delta-seconds (`"120"`) or an HTTP-date
/// (`"Wed, 21 Oct 2015 07:28:00 GMT"`). Dates in the past yield [`Duration::ZERO`].
#[must_use]
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = value.trim();
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    let target = SystemTime::from(date);
    Some(target.duration_since(now).unwrap_or(Duration::ZERO))
}
