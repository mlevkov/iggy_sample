//! High-level wrapper around the Iggy SDK client.
//!
//! This module provides a production-ready wrapper around the Iggy client with:
//!
//! - **Connection Resilience**: Automatic reconnection with exponential backoff
//! - **Operation Timeouts**: All operations are bounded by configurable timeout
//! - **Health Monitoring**: Background health checks to detect connection issues early
//! - **Error Handling**: All operations return `AppResult` with descriptive errors
//! - **Observability**: Comprehensive tracing instrumentation for all operations
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                    IggyClientWrapper                        │
//! │  ┌─────────────────┐  ┌──────────────────────────────────┐  │
//! │  │ Connection      │  │ Operations                       │  │
//! │  │ Manager         │  │ - send_event/send_events_batch   │  │
//! │  │ - connect()     │  │ - poll_messages                  │  │
//! │  │ - reconnect()   │  │ - create/delete stream/topic     │  │
//! │  │ - health_check()│  │ - list streams/topics            │  │
//! │  └─────────────────┘  └──────────────────────────────────┘  │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Module Structure
//!
//! - `circuit_breaker` - Fail-fast state machine with token-limited probing
//! - `connection` - Connection state tracking for reconnection coordination
//! - `events` - Connection state driven by the SDK's diagnostic events
//! - `lanes` - Frees SDK lanes that an unknown outcome blocks (`settled`)
//! - `params` - Parameter types like `PollParams`
//! - `helpers` - Utility functions for identifier conversion and jitter
//! - `resilience` - Timeout/breaker/reconnect-retry composition (`run_resilient`)
//! - `scopeguard` - RAII guard for cleanup on drop
//! - `seeds` - Ordered server addresses from the connection string, tried in
//!   turn when a client is built (startup and each reconnect)
//!
//! # Connection Resilience (two layers)
//!
//! The SDK itself provides transport-level reconnection for connection-string
//! clients, with jittered backoff from 1 s. While it is still retrying, an
//! operation waits inside the SDK, up to its 30 s deadline, rather than
//! erroring. The gateway caps the retries at 3 unless the connection string
//! sets them (`seeds::DEFAULT_RECONNECTION_RETRIES`, ADR-0003), so during a
//! longer outage the SDK answers `NotConnected` instead. On top of that, this
//! wrapper adds:
//! - Per-operation timeouts (so requests never block unboundedly in the SDK)
//! - Circuit breaking driven by classified connection errors AND timeouts
//! - Live health probes (`health_check`) that keep the connection state, and
//!   therefore `/health` and `/ready`, truthful
//! - The SDK's diagnostic events (`follow_connection_events`), which mark a
//!   lost connection down at once instead of at the next probe
//! - App-level reconnection with exponential backoff + jitter as a second
//!   line of defense, for error classes that escape the SDK's internal retry
//!   (see `helpers::classify_iggy_error`)
//! - Lane settling (`lanes::settled`) around every SDK call that takes a
//!   lane, so an unknown outcome or a cancelled send cannot block later
//!   sends to the same partition for the life of the client
//!
//! # Example
//!
//! ```rust,ignore
//! let client = IggyClientWrapper::new(config).await?;
//! client.initialize_defaults().await?;
//!
//! // Send events - automatic reconnection on failure
//! client.send_event_default(&event, None).await?;
//! ```

mod circuit_breaker;
mod connection;
mod events;
mod helpers;
mod lanes;
mod params;
mod resilience;
mod scopeguard;
pub(crate) mod seeds;

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use iggy::prelude::*;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, instrument, warn};

use crate::config::Config;
use crate::error::{AppError, AppResult};
use crate::models::{Event, TopicOptions, TopicOptionsView};
use crate::validation::MAX_PARTITION_KEY_LENGTH;

// Re-exports for public API
// Crate-internal: the breaker is a mechanism of the resilience executor, not
// part of this crate's surface. Nothing outside `src/iggy_client/` referenced
// these, and keeping them public would force every subsequent signature change
// in TD-2026-07-09 to be a semver break for no consumer's benefit.
pub(crate) use circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};
pub use connection::ConnectionState;
pub use helpers::{rand_jitter, to_identifier};
pub use params::PollParams;

// Internal-only: the error classifier's fallback contract (must be a
// NON-connection variant) is too easy to violate to expose publicly.
use helpers::{classify_connect_error, classify_iggy_error};
use lanes::{send_settled, settled};
use seeds::SeedRing;

// =============================================================================
// Constants
// =============================================================================

/// Jitter percentage for exponential backoff (±20%).
///
/// Adding randomness to retry delays prevents the "thundering herd" problem
/// where many clients reconnect simultaneously after a server restart.
const BACKOFF_JITTER_PERCENT: f64 = 0.2;

/// Minimum delay between reconnection attempts in milliseconds.
///
/// Even with exponential backoff, we never retry faster than this to avoid
/// overwhelming a recovering server.
const MIN_RECONNECT_DELAY_MS: u64 = 100;

/// Maximum backoff exponent. `max_ms` caps the delay long before this in any
/// realistic configuration; the clamp only exists so the shift can never
/// overflow with an unbounded attempt counter.
const MAX_BACKOFF_EXPONENT: u32 = 32;

/// Compute the reconnection delay for `attempt` (1-indexed): exponential
/// backoff from `base_ms`, jittered by ±[`BACKOFF_JITTER_PERCENT`], clamped to
/// `[MIN_RECONNECT_DELAY_MS, max_ms]`.
///
/// `jitter_unit` is a random value in `[0, 1)` (see [`rand_jitter`]). The cap
/// is applied AFTER jitter so the delay never exceeds the configured maximum,
/// and all arithmetic saturates so an unbounded attempt counter (infinite
/// retries are the default) cannot overflow.
fn backoff_delay_ms(attempt: u32, base_ms: u64, max_ms: u64, jitter_unit: f64) -> u64 {
    let exponent = attempt.saturating_sub(1).min(MAX_BACKOFF_EXPONENT);
    let raw = base_ms.saturating_mul(2u64.saturating_pow(exponent));
    let capped = raw.min(max_ms);

    let jitter = (capped as f64 * BACKOFF_JITTER_PERCENT * (jitter_unit * 2.0 - 1.0)) as i64;
    let jittered = (capped as i64).saturating_add(jitter).max(0) as u64;

    jittered.clamp(MIN_RECONNECT_DELAY_MS.min(max_ms), max_ms)
}

// =============================================================================
// IggyClientWrapper
// =============================================================================

/// Production-ready wrapper around the Iggy client.
///
/// Provides automatic reconnection, health monitoring, circuit breaker protection,
/// and consistent error handling for all Iggy operations. Thread-safe and designed
/// for concurrent access.
///
/// # Circuit Breaker
///
/// The client includes a circuit breaker that prevents request pile-up during outages:
/// - **Closed** (normal): All requests pass through
/// - **Open** (failing): Requests fail fast without attempting the operation
/// - **Half-Open** (recovery): Probes limited to `success_threshold` tokens
///   per `open_duration` window; excess requests fail fast. Each admitted
///   probe owns its token and returns it unless its outcome was recorded (see
///   `circuit_breaker` module docs for ownership and the re-grant rules)
///
/// # Performance Considerations
///
/// The client uses `RwLock<IggyClient>` for thread-safe reconnection support.
/// Most operations only need a read lock (concurrent reads allowed), but
/// reconnection requires a write lock which blocks all other operations.
///
/// ## Design Decision: tokio::sync::RwLock
///
/// We chose `tokio::sync::RwLock` over alternatives because:
/// - **Simplicity**: Standard async-aware lock with clear semantics
/// - **Correctness**: Prevents data races during reconnection
/// - **Sufficient for most use cases**: Contention only occurs during reconnection
///
/// ## Scaling Beyond 10k RPS
///
/// If profiling shows RwLock contention as a bottleneck, consider:
/// - `parking_lot::RwLock` for better performance under contention
/// - `arc_swap::ArcSwap` for lock-free client swapping during reconnect
/// - Connection pool pattern with multiple `IggyClient` instances
/// - Message batching to reduce lock acquisition frequency
///
/// Profile first—premature optimization often adds complexity without benefit.
#[derive(Clone)]
pub struct IggyClientWrapper {
    /// The underlying Iggy client (behind RwLock for reconnection)
    /// See struct-level docs for performance considerations.
    client: Arc<RwLock<IggyClient>>,
    /// Application configuration (shared; never mutated after construction)
    config: Arc<Config>,
    /// Deadline applied to operations issued through THIS view.
    ///
    /// Equals `config.operation_timeout` on the root wrapper; request-scoped
    /// views created by [`Self::with_timeout`] carry a shorter (or equal,
    /// when the header matches the global) value. Kept
    /// separate from `config` so a per-request deadline can never leak into
    /// process-global machinery (reconnect sessions, health probes), which
    /// always reads `config.operation_timeout`.
    op_deadline: Duration,
    /// Connection state tracking
    state: Arc<ConnectionState>,
    /// Circuit breaker for fail-fast during outages
    circuit_breaker: Arc<CircuitBreaker>,
    /// Servers to build a client against, in order (`seeds`)
    seeds: Arc<SeedRing>,
}

/// Clamp a requested per-request deadline to the configured global timeout:
/// a client may SHORTEN the deadline, never extend it.
fn clamp_deadline(requested: Duration, global: Duration) -> Duration {
    requested.min(global)
}

impl IggyClientWrapper {
    /// Create a new Iggy client wrapper from configuration.
    ///
    /// Establishes the initial connection to the Iggy server, bounded by
    /// `OPERATION_TIMEOUT_SECS`. The SDK's own transport-level reconnection
    /// (enabled by default for connection-string clients) would otherwise
    /// retry indefinitely and hang startup when the server is down.
    ///
    /// # Errors
    ///
    /// Returns `AppError::ConnectionFailed` if:
    /// - The connection string is invalid
    /// - The server is unreachable within the operation timeout
    /// - Authentication fails
    // Never record the connection string: it holds the credentials.
    #[instrument(skip(config))]
    pub async fn new(config: Config) -> AppResult<Self> {
        let seeds = seeds::expand(&config.iggy_connection_string)
            .ok()
            .and_then(SeedRing::new)
            .ok_or_else(|| {
                AppError::ConfigError("IGGY_CONNECTION_STRING is not valid".to_string())
            })?;
        info!(seeds = %seeds.addresses(), "Initializing Iggy client");

        let client = seeds::connect_first_reachable(&seeds, config.operation_timeout).await?;

        // Initialize circuit breaker from config
        let circuit_breaker_config = CircuitBreakerConfig::new(
            config.circuit_breaker_failure_threshold,
            config.circuit_breaker_success_threshold,
            config.circuit_breaker_open_duration,
        );

        let wrapper = Self {
            client: Arc::new(RwLock::new(client)),
            op_deadline: config.operation_timeout,
            config: Arc::new(config),
            state: Arc::new(ConnectionState::new()),
            circuit_breaker: Arc::new(CircuitBreaker::new(circuit_breaker_config)),
            seeds: Arc::new(seeds),
        };
        wrapper.state.set_connected(true);
        info!(
            seed = wrapper.seeds.current().address(),
            "Successfully connected to Iggy server"
        );

        Ok(wrapper)
    }

    // =========================================================================
    // Connection Management
    // =========================================================================

    /// Connect to the Iggy server.
    ///
    /// This is called automatically during construction and reconnection.
    /// Direct calls are rarely needed.
    #[instrument(skip(self))]
    pub async fn connect(&self) -> AppResult<()> {
        let client = self.client.read().await;

        client.connect().await.map_err(classify_connect_error)?;

        self.state.set_connected(true);
        info!("Successfully connected to Iggy server");

        Ok(())
    }

    /// Check if the client is currently connected.
    ///
    /// Note: This reflects the last known state. Use `health_check()` for
    /// a live connectivity test.
    pub fn is_connected(&self) -> bool {
        self.state.is_connected()
    }

    /// Perform a live connectivity check against the Iggy server.
    ///
    /// Sends a `ping` bounded by the configured operation timeout and updates
    /// the tracked connection state with the result. This is what keeps
    /// `/health` and `/ready` truthful during an outage: the SDK's internal
    /// transport reconnection swallows most mid-operation failures, so without
    /// an active probe the connected flag would stay latched at its startup
    /// value.
    ///
    /// Called periodically by the background health-check task; safe to call
    /// from handlers as well.
    ///
    /// # Lock interaction
    ///
    /// The wrapper read guard is held for the probe's duration (the SDK
    /// client is not `Clone`, so the handle cannot be snapshotted out).
    /// During an outage a probe can hold it for up to the operation timeout,
    /// delaying — but not cancelling — a concurrent reconnect swap, which
    /// runs in a detached task (see `reconnect_bounded`) and simply acquires
    /// the write lock when the probe finishes. A probe that started against
    /// the OLD client and completes after a swap may briefly overwrite the
    /// fresh connected state; the next tick corrects it.
    pub async fn health_check(&self) -> bool {
        let result = {
            let client = self.client.read().await;
            tokio::time::timeout(self.config.operation_timeout, client.ping()).await
        };

        let healthy = matches!(result, Ok(Ok(())));
        self.state.set_connected(healthy);
        crate::metrics::set_connection_status(healthy);
        if !healthy {
            debug!("Live health check failed: server did not answer ping in time");
        }
        healthy
    }

    /// Attempt to reconnect to the Iggy server with exponential backoff.
    ///
    /// This method is called automatically when operations fail due to connection issues.
    /// It implements exponential backoff with jitter to prevent thundering herd problems.
    ///
    /// # Concurrency
    ///
    /// If multiple tasks call reconnect simultaneously, only one will actually perform
    /// the reconnection. Others will wait efficiently using `Notify` (no busy-wait).
    ///
    /// # Returns
    ///
    /// - `Ok(())` if reconnection succeeds
    /// - `Err(AppError::ConnectionFailed)` if max attempts exceeded or reconnection fails
    #[instrument(skip(self))]
    async fn reconnect(&self) -> AppResult<()> {
        // Prevent multiple concurrent reconnection attempts
        if !self.state.start_reconnecting() {
            debug!("Reconnection already in progress, waiting for completion...");

            // Wait efficiently for the other reconnection to complete
            self.state.wait_for_reconnection().await;

            return if self.state.is_connected() {
                debug!("Reconnection by another task succeeded");
                Ok(())
            } else {
                Err(AppError::ConnectionFailed(
                    "Reconnection failed (attempted by another task)".to_string(),
                ))
            };
        }

        // Guard to ensure we always mark reconnection as complete
        let _guard = scopeguard::guard(|| {
            self.state.stop_reconnecting();
        });

        self.state.set_connected(false);
        // Start each reconnection session with a fresh attempt counter so a
        // previously exhausted session cannot poison this one into failing
        // immediately (and so the backoff exponent reflects THIS session).
        self.state.reset_attempts();
        let max_attempts = self.config.max_reconnect_attempts;

        loop {
            let attempt = self.state.increment_attempts();
            crate::metrics::record_reconnect_attempt();

            // Check if we've exceeded max attempts (0 = infinite)
            if max_attempts > 0 && attempt > max_attempts {
                error!(
                    attempts = attempt - 1,
                    max_attempts, "Maximum reconnection attempts exceeded"
                );
                return Err(AppError::ConnectionFailed(format!(
                    "Failed to reconnect after {} attempts",
                    max_attempts
                )));
            }

            let final_delay = backoff_delay_ms(
                attempt,
                self.config.reconnect_base_delay.as_millis() as u64,
                self.config.reconnect_max_delay.as_millis() as u64,
                rand_jitter(),
            );

            warn!(
                attempt,
                delay_ms = final_delay,
                "Attempting to reconnect to Iggy server"
            );

            sleep(Duration::from_millis(final_delay)).await;

            // Create a new client instance for reconnection, on the seed
            // that worked last; each failed attempt moves to the next seed.
            let seed = self.seeds.current();
            match IggyClient::from_connection_string(seed.connection_string()) {
                Ok(new_client) => {
                    // Bound the connect: the SDK's internal reconnection would
                    // otherwise retry inside connect() indefinitely. HALF the
                    // GLOBAL operation timeout (never a request-scoped
                    // deadline — see `with_timeout`) so that a caller waiting
                    // at the global deadline sees a failed attempt exit
                    // through the cleanup arms below before its own deadline
                    // elapses. (Callers on a SHORTER scoped deadline may
                    // still time out mid-attempt; they just report the
                    // timeout while the session continues.)
                    let attempt_timeout = self.config.operation_timeout / 2;
                    match tokio::time::timeout(attempt_timeout, new_client.connect()).await {
                        Ok(Ok(())) => {}
                        // A protocol mismatch will not heal on retry; with the
                        // default MAX_RECONNECT_ATTEMPTS=0 (infinite) the
                        // session would otherwise spin forever.
                        Ok(Err(e @ IggyError::IncompatibleProtocolVersion(..))) => {
                            error!(attempt, error = %e, "Server protocol is incompatible; giving up reconnection");
                            let _ = new_client.shutdown().await;
                            return Err(classify_connect_error(e));
                        }
                        Ok(Err(e)) => {
                            warn!(attempt, seed = seed.address(), error = %e, "Reconnection attempt failed");
                            self.seeds.advance();
                            // Best-effort cleanup: connect() may already have
                            // spawned the SDK's detached heartbeat task, which
                            // Drop alone does not stop.
                            let _ = new_client.shutdown().await;
                            continue;
                        }
                        Err(_) => {
                            warn!(
                                attempt,
                                seed = seed.address(),
                                "Reconnection attempt timed out"
                            );
                            self.seeds.advance();
                            let _ = new_client.shutdown().await;
                            continue;
                        }
                    }

                    // Successfully reconnected - swap the client and shut down
                    // the old one. Without shutdown() the old client's detached
                    // heartbeat task keeps running and can re-establish a
                    // zombie connection to the server (observed on SDK 0.10;
                    // 0.12 clients still run a keepalive task that redials).
                    let mut client_guard = self.client.write().await;
                    let old_client = std::mem::replace(&mut *client_guard, new_client);
                    drop(client_guard);
                    // Before the shutdown below: it publishes Shutdown on the
                    // old client's events, which the event follower must
                    // already know to discard (see `events`).
                    self.state.mark_client_swapped();
                    if let Err(e) = old_client.shutdown().await {
                        // This call exists to kill the old heartbeat task; if
                        // it fails, a zombie connection may persist - worth a
                        // warning (reconnects are rare, no spam risk).
                        warn!(error = %e, "Old client shutdown failed; its heartbeat task may persist");
                    }

                    self.state.set_connected(true);
                    info!(
                        attempt,
                        seed = seed.address(),
                        "Successfully reconnected to Iggy server"
                    );
                    return Ok(());
                }
                Err(e) => {
                    warn!(attempt, error = %e, "Failed to create new client");
                    continue;
                }
            }
        }
    }

    /// Reconnect, bounded by this view's deadline from the caller's side.
    ///
    /// The session runs in a SPAWNED task and the caller awaits its
    /// `JoinHandle` under the deadline. This is a cancellation-safety
    /// requirement, not a style choice: dropping the reconnect future at
    /// its commit-point awaits (between `connect()` succeeding and the
    /// swap/shutdown completing) would leak a fully-connected client whose
    /// detached SDK heartbeat task can never be shut down — it holds the
    /// inner client Arc and only exits on `ClientShutdown`, which nothing
    /// can send once the handle is gone. Dropping a `JoinHandle` does NOT
    /// cancel the task, so when the caller's deadline expires the session
    /// keeps running in the background and completes (or fails) cleanly;
    /// the caller just reports the timeout, and waiters on a later attempt
    /// join the still-running session as followers.
    ///
    /// Only the caller's WAIT uses the (possibly request-scoped)
    /// `op_deadline`; the session itself derives its per-attempt connect
    /// bound from the global `config.operation_timeout` (see `reconnect`)
    /// and, at the default infinite-retry setting, is unbounded as a whole
    /// — so a short-deadline request can never cripple the shared
    /// reconnect session.
    async fn reconnect_bounded(&self) -> AppResult<()> {
        let timeout = self.op_deadline;
        let this = self.clone();
        let session = tokio::spawn(async move { this.reconnect().await });

        match tokio::time::timeout(timeout, session).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_error)) => Err(AppError::Internal(format!(
                "Reconnection task failed: {join_error}"
            ))),
            Err(_) => Err(AppError::ConnectionFailed(format!(
                "Reconnection did not complete within {:?} (continuing in background)",
                timeout
            ))),
        }
    }

    /// Execute an operation with automatic reconnection on connection failure.
    ///
    /// This is the core resilience mechanism: circuit-breaker gate, timeout
    /// bound, and reconnect-plus-single-retry on classified connection
    /// errors. The composition itself lives in [`resilience::run_resilient`]
    /// (see its module docs for the full semantics, worst-case latency, and
    /// breaker false-positive analysis); this method binds it to the
    /// wrapper's breaker, this view's deadline, tracked connection state,
    /// and bounded reconnect session.
    ///
    /// A timeout counts as a circuit-breaker failure only when this view
    /// runs at the global deadline: a client-shortened deadline expiring
    /// says nothing about an outage, and letting it feed the shared breaker
    /// would let one client open the circuit for everyone.
    async fn with_reconnect<F, Fut, T>(&self, operation: F) -> AppResult<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = AppResult<T>>,
    {
        let timeout_is_outage_signal = self.op_deadline >= self.config.operation_timeout;
        resilience::run_resilient(
            &self.circuit_breaker,
            self.op_deadline,
            timeout_is_outage_signal,
            || self.state.is_connected(),
            || self.reconnect_bounded(),
            operation,
        )
        .await
    }

    // =========================================================================
    // Stream & Topic Initialization
    // =========================================================================

    /// Ensure the specified stream exists, creating it if necessary.
    ///
    /// This is idempotent - calling it multiple times with the same name
    /// will not create duplicate streams.
    #[instrument(skip(self))]
    pub async fn ensure_stream(&self, name: &str) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(name, "stream")?;

            match client.get_stream(&stream_id).await {
                Ok(Some(_)) => {
                    debug!(stream = name, "Stream already exists");
                    Ok(())
                }
                Ok(None) => {
                    info!(stream = name, "Creating stream");
                    let options = StreamCreateOptions::default();
                    match settled(&client, || client.create_stream(name, &options)).await {
                        Ok(_) => Ok(()),
                        // Lost a creation race (e.g. two replicas starting
                        // simultaneously) - the stream exists, which is all
                        // this method guarantees.
                        Err(IggyError::StreamNameAlreadyExists(_)) => {
                            debug!(stream = name, "Stream was created concurrently");
                            Ok(())
                        }
                        Err(e) => Err(classify_iggy_error(e, AppError::StreamError)),
                    }
                }
                // Don't swallow the lookup error: a transient or permission
                // failure here is not "stream missing", and blindly creating
                // would surface a misleading already-exists error instead.
                Err(e) => Err(classify_iggy_error(e, AppError::StreamError)),
            }
        })
        .await
    }

    /// Ensure the specified topic exists within a stream, creating it with
    /// `options` if necessary.
    ///
    /// This is idempotent - calling it multiple times with the same parameters
    /// will not create duplicate topics. Topic options are fixed at creation,
    /// so an existing topic keeps its own; any that contradict `options` are
    /// logged as a warning.
    #[instrument(skip(self))]
    pub async fn ensure_topic(
        &self,
        stream: &str,
        topic: &str,
        partitions: u32,
        options: &TopicOptions,
    ) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            match client.get_topic(&stream_id, &topic_id).await {
                Ok(Some(existing)) => {
                    debug!(stream, topic, "Topic already exists");
                    let stored = TopicOptionsView::from_stored(&existing.options);
                    for difference in options.differences(&stored) {
                        warn!(
                            stream,
                            topic,
                            option = difference.key,
                            configured = %difference.wanted,
                            stored = %difference.stored,
                            "Existing topic keeps its own option: topic options are fixed \
                             at creation, so recreate the topic to apply the configured value"
                        );
                    }
                    Ok(())
                }
                Ok(None) => {
                    info!(stream, topic, partitions, "Creating topic");
                    let options = options.create_options(partitions);
                    match settled(&client, || client.create_topic(&stream_id, topic, &options))
                        .await
                    {
                        Ok(_) => Ok(()),
                        // Lost a creation race - the topic exists, which is
                        // all this method guarantees.
                        Err(IggyError::TopicNameAlreadyExists(_, _)) => {
                            debug!(stream, topic, "Topic was created concurrently");
                            Ok(())
                        }
                        Err(e) => Err(classify_iggy_error(e, AppError::TopicError)),
                    }
                }
                // Don't swallow the lookup error (see ensure_stream).
                Err(e) => Err(classify_iggy_error(e, AppError::TopicError)),
            }
        })
        .await
    }

    /// Initialize default stream and topic from configuration.
    ///
    /// Call this after creating the wrapper to ensure the default
    /// stream and topic exist before sending messages.
    #[instrument(skip(self))]
    pub async fn initialize_defaults(&self) -> AppResult<()> {
        self.ensure_stream(&self.config.default_stream).await?;
        self.ensure_topic(
            &self.config.default_stream,
            &self.config.default_topic,
            self.config.topic_partitions,
            &self.config.default_topic_options,
        )
        .await?;
        Ok(())
    }

    // =========================================================================
    // Message Sending
    // =========================================================================

    /// Send an event to the specified stream and topic.
    ///
    /// # Arguments
    ///
    /// * `stream` - Target stream name
    /// * `topic` - Target topic name
    /// * `event` - The event to send
    /// * `partition_key` - Optional key for consistent partition routing
    ///
    /// # Partition Routing
    ///
    /// - If `partition_key` is provided, messages with the same key always go
    ///   to the same partition (useful for ordered processing per entity)
    /// - If `None`, messages are distributed using balanced partitioning
    #[instrument(skip(self, event), fields(event_id = %event.id, event_type = %event.event_type))]
    pub async fn send_event(
        &self,
        stream: &str,
        topic: &str,
        event: &Event,
        partition_key: Option<&str>,
    ) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;

            let payload = serde_json::to_string(event)?;
            let message =
                IggyMessage::from_str(&payload).map_err(|e| AppError::SendError(e.to_string()))?;

            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            let partitioning = match partition_key {
                Some(key) => Partitioning::messages_key_str(key).map_err(|e| {
                    // The key's length is the only thing the SDK checks here:
                    // a client mistake, not a failed send.
                    AppError::BadRequest(format!(
                        "partition_key must be 1 to {MAX_PARTITION_KEY_LENGTH} bytes ({e})"
                    ))
                })?,
                None => Partitioning::balanced(),
            };

            let mut messages = vec![message];
            send_settled(&client, &stream_id, &topic_id, &partitioning, &mut messages)
                .await
                .map_err(|e| classify_iggy_error(e, AppError::SendError))?;

            debug!(event_id = %event.id, "Event sent successfully");
            Ok(())
        })
        .await
    }

    /// Send an event to the default stream and topic.
    ///
    /// Convenience method that uses the configured default stream and topic.
    pub async fn send_event_default(
        &self,
        event: &Event,
        partition_key: Option<&str>,
    ) -> AppResult<()> {
        self.send_event(
            &self.config.default_stream,
            &self.config.default_topic,
            event,
            partition_key,
        )
        .await
    }

    /// Send multiple events in a single batch to the specified stream and topic.
    ///
    /// This is significantly more efficient than sending messages individually
    /// as it uses a single network round-trip for all messages.
    ///
    /// # Performance
    ///
    /// - Single network call for all messages
    /// - Reduced serialization overhead
    /// - Better throughput for high-volume scenarios
    ///
    /// # Arguments
    ///
    /// * `stream` - Target stream name
    /// * `topic` - Target topic name
    /// * `events` - Slice of events to send (empty slice is a no-op)
    /// * `partition_key` - Optional key for consistent partition routing
    #[instrument(skip(self, events), fields(batch_size = events.len()))]
    pub async fn send_events_batch(
        &self,
        stream: &str,
        topic: &str,
        events: &[Event],
        partition_key: Option<&str>,
    ) -> AppResult<()> {
        if events.is_empty() {
            return Ok(());
        }

        self.with_reconnect(|| async {
            let client = self.client.read().await;

            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            let partitioning = match partition_key {
                Some(key) => Partitioning::messages_key_str(key).map_err(|e| {
                    // The key's length is the only thing the SDK checks here:
                    // a client mistake, not a failed send.
                    AppError::BadRequest(format!(
                        "partition_key must be 1 to {MAX_PARTITION_KEY_LENGTH} bytes ({e})"
                    ))
                })?,
                None => Partitioning::balanced(),
            };

            // Convert all events to messages in one pass
            let mut messages: Vec<IggyMessage> = events
                .iter()
                .map(|event| {
                    let payload = serde_json::to_string(event)?;
                    IggyMessage::from_str(&payload).map_err(|e| AppError::SendError(e.to_string()))
                })
                .collect::<AppResult<Vec<_>>>()?;

            // Send all messages in a single network call
            send_settled(&client, &stream_id, &topic_id, &partitioning, &mut messages)
                .await
                .map_err(|e| classify_iggy_error(e, AppError::SendError))?;

            debug!(batch_size = events.len(), "Batch sent successfully");
            Ok(())
        })
        .await
    }

    /// Send multiple events in a batch to the default stream and topic.
    pub async fn send_events_batch_default(
        &self,
        events: &[Event],
        partition_key: Option<&str>,
    ) -> AppResult<()> {
        self.send_events_batch(
            &self.config.default_stream,
            &self.config.default_topic,
            events,
            partition_key,
        )
        .await
    }

    // =========================================================================
    // Message Polling
    // =========================================================================

    /// Poll messages from a topic using a parameter struct.
    ///
    /// This is the primary polling method. Parameters are grouped in `PollParams`
    /// for a cleaner API and easier extension.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let params = PollParams::new(1, 1)
    ///     .with_count(50)
    ///     .with_auto_commit(true);
    ///
    /// let messages = client.poll_messages("stream", "topic", params).await?;
    /// ```
    ///
    /// # Consumer Offsets
    ///
    /// Polling uses a standalone consumer (not a consumer group). Each unique
    /// `consumer_id` maintains its own offset. Use the same ID across restarts
    /// to resume from the last committed position.
    #[instrument(skip(self, params), fields(partition_id = params.partition_id, consumer_id = params.consumer_id))]
    pub async fn poll_messages(
        &self,
        stream: &str,
        topic: &str,
        params: PollParams,
    ) -> AppResult<PolledMessages> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;

            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            let consumer =
                Consumer::new(Identifier::numeric(params.consumer_id).map_err(|_| {
                    AppError::BadRequest(format!("Invalid consumer ID: {}", params.consumer_id))
                })?);

            let strategy = match params.offset {
                Some(off) => PollingStrategy::offset(off),
                None => PollingStrategy::next(),
            };

            // OnRead is 0.12's auto-commit: the server stores the offset of
            // the last message as part of the read. The byte cap stays at the
            // SDK default (1 MiB), so a large `count` can return fewer
            // messages; `current_offset` tells the caller where to resume.
            let options = PollOptions {
                count: params.count,
                commit: if params.auto_commit {
                    CommitPolicy::OnRead
                } else {
                    CommitPolicy::Manual
                },
                ..PollOptions::default()
            };

            let messages = settled(&client, || {
                client.poll_messages(
                    &stream_id,
                    &topic_id,
                    params.partition_id,
                    &consumer,
                    &strategy,
                    options,
                )
            })
            .await
            .map_err(|e| classify_iggy_error(e, AppError::PollError))?;

            debug!(
                count = messages.messages.len(),
                stream, topic, "Messages polled successfully"
            );

            Ok(messages)
        })
        .await
    }

    /// Poll messages from the default stream and topic.
    pub async fn poll_messages_default(&self, params: PollParams) -> AppResult<PolledMessages> {
        self.poll_messages(
            &self.config.default_stream,
            &self.config.default_topic,
            params,
        )
        .await
    }

    // =========================================================================
    // Stream & Topic Management
    // =========================================================================

    /// Get stream information.
    #[instrument(skip(self))]
    pub async fn get_stream(&self, name: &str) -> AppResult<StreamDetails> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(name, "stream")?;

            client
                .get_stream(&stream_id)
                .await
                .map_err(|e| classify_iggy_error(e, AppError::StreamError))?
                .ok_or_else(|| AppError::NotFound(format!("Stream '{}' not found", name)))
        })
        .await
    }

    /// Get topic information.
    #[instrument(skip(self))]
    pub async fn get_topic(&self, stream: &str, topic: &str) -> AppResult<TopicDetails> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            client
                .get_topic(&stream_id, &topic_id)
                .await
                .map_err(|e| classify_iggy_error(e, AppError::TopicError))?
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "Topic '{}' in stream '{}' not found",
                        topic, stream
                    ))
                })
        })
        .await
    }

    /// Cluster metadata: the roster with each node's role and health, as the
    /// connected server reports it. A server with clustering off reports
    /// itself as a one-node cluster named `single-node`.
    #[instrument(skip(self))]
    pub async fn cluster_metadata(&self) -> AppResult<ClusterMetadata> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            client
                .get_cluster_metadata()
                .await
                .map_err(|e| classify_iggy_error(e, AppError::Internal))
        })
        .await
    }

    /// List all streams.
    #[instrument(skip(self))]
    pub async fn list_streams(&self) -> AppResult<Vec<Stream>> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;

            client
                .get_streams()
                .await
                .map_err(|e| classify_iggy_error(e, AppError::StreamError))
        })
        .await
    }

    /// List all topics in a stream.
    #[instrument(skip(self))]
    pub async fn list_topics(&self, stream: &str) -> AppResult<Vec<Topic>> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(stream, "stream")?;

            client
                .get_topics(&stream_id)
                .await
                .map_err(|e| classify_iggy_error(e, AppError::TopicError))
        })
        .await
    }

    /// Create a new stream.
    #[instrument(skip(self))]
    pub async fn create_stream(&self, name: &str) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;

            let options = StreamCreateOptions::default();
            settled(&client, || client.create_stream(name, &options))
                .await
                .map_err(|e| classify_iggy_error(e, AppError::StreamError))?;

            info!(stream = name, "Stream created");
            Ok(())
        })
        .await
    }

    /// Create a new topic.
    #[instrument(skip(self))]
    pub async fn create_topic(
        &self,
        stream: &str,
        topic: &str,
        partitions: u32,
        options: &TopicOptions,
    ) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(stream, "stream")?;

            let options = options.create_options(partitions);
            settled(&client, || client.create_topic(&stream_id, topic, &options))
                .await
                .map_err(|e| classify_iggy_error(e, AppError::TopicError))?;

            info!(stream, topic, partitions, "Topic created");
            Ok(())
        })
        .await
    }

    /// Delete a stream.
    ///
    /// **Warning**: This permanently deletes the stream and all its topics/messages.
    #[instrument(skip(self))]
    pub async fn delete_stream(&self, name: &str) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(name, "stream")?;

            settled(&client, || client.delete_stream(&stream_id))
                .await
                .map_err(|e| classify_iggy_error(e, AppError::StreamError))?;

            warn!(stream = name, "Stream deleted");
            Ok(())
        })
        .await
    }

    /// Delete a topic.
    ///
    /// **Warning**: This permanently deletes the topic and all its messages.
    #[instrument(skip(self))]
    pub async fn delete_topic(&self, stream: &str, topic: &str) -> AppResult<()> {
        self.with_reconnect(|| async {
            let client = self.client.read().await;
            let stream_id = to_identifier(stream, "stream")?;
            let topic_id = to_identifier(topic, "topic")?;

            settled(&client, || client.delete_topic(&stream_id, &topic_id))
                .await
                .map_err(|e| classify_iggy_error(e, AppError::TopicError))?;

            warn!(stream, topic, "Topic deleted");
            Ok(())
        })
        .await
    }

    // =========================================================================
    // Accessors
    // =========================================================================

    /// Get the default stream name from config.
    pub fn default_stream(&self) -> &str {
        &self.config.default_stream
    }

    /// Get the default topic name from config.
    pub fn default_topic(&self) -> &str {
        &self.config.default_topic
    }

    /// Get a reference to the configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Return a view of this wrapper whose operations are bounded by
    /// `timeout` instead of the configured `OPERATION_TIMEOUT_SECS`.
    ///
    /// This is how the `X-Request-Timeout` header propagates into the Iggy
    /// call path: handlers scope the client to the request's deadline. The
    /// bound is clamped to the configured global timeout — a client may
    /// SHORTEN the deadline, never extend it.
    ///
    /// All `Arc`'d internals (SDK client, config, connection state, circuit
    /// breaker) are shared with the parent; the scoped view carries only a
    /// different `op_deadline`, so the clone is cheap and process-global
    /// machinery is untouched: a reconnect session triggered under a scoped
    /// view has its caller wait bounded by the shortened deadline, but the
    /// session itself (and health probes) always run at the global
    /// `config.operation_timeout`. Timeouts observed under a shortened
    /// deadline are NOT recorded as circuit-breaker failures (see
    /// `with_reconnect`) — a client-chosen deadline expiring is not an
    /// outage signal.
    #[must_use]
    pub fn with_timeout(&self, timeout: Duration) -> Self {
        let mut scoped = self.clone();
        // Clamp against THIS view's deadline (not just the global) so
        // re-scoping is shrink-only: a view scoped to 1s can never be
        // widened back toward the global by a second with_timeout call.
        scoped.op_deadline = clamp_deadline(timeout, self.op_deadline);
        scoped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a wrapper without connecting (from_connection_string only
    /// parses). Lets the tests below pin the with_timeout WIRING — the
    /// round-2 review mutation-proved that deleting the clamp passed the
    /// entire suite when only the free function was tested.
    #[allow(clippy::expect_used)]
    fn unconnected_wrapper() -> IggyClientWrapper {
        let config = Config::default();
        let seeds = seeds::expand(&config.iggy_connection_string)
            .ok()
            .and_then(SeedRing::new)
            .expect("default connection string expands");
        let client = IggyClient::from_connection_string(seeds.current().connection_string())
            .expect("default connection string parses");
        IggyClientWrapper {
            client: Arc::new(RwLock::new(client)),
            op_deadline: config.operation_timeout,
            config: Arc::new(config),
            state: Arc::new(ConnectionState::new()),
            circuit_breaker: Arc::new(CircuitBreaker::default()),
            seeds: Arc::new(seeds),
        }
    }

    #[test]
    fn test_with_timeout_wiring_clamps_and_is_shrink_only() {
        let root = unconnected_wrapper();
        let global = root.config.operation_timeout;
        assert_eq!(root.op_deadline, global, "root runs at the global deadline");

        // Shorten: honored.
        let scoped = root.with_timeout(Duration::from_millis(100));
        assert_eq!(scoped.op_deadline, Duration::from_millis(100));

        // Extend: clamped to the global (TD-2026-07-04 security property,
        // now pinned at the wiring level, not just the free function).
        let extended = root.with_timeout(global + Duration::from_secs(270));
        assert_eq!(extended.op_deadline, global);

        // Re-scoping a scoped view is shrink-only: it can never widen back
        // toward the global.
        let rescoped = scoped.with_timeout(Duration::from_secs(10));
        assert_eq!(rescoped.op_deadline, Duration::from_millis(100));

        // The outage-signal predicate derives correctly from the wiring.
        assert!(root.op_deadline >= root.config.operation_timeout);
        assert!(scoped.op_deadline < scoped.config.operation_timeout);
    }

    #[test]
    fn test_clamp_deadline_shortens() {
        // A client may shorten the deadline below the global bound.
        assert_eq!(
            clamp_deadline(Duration::from_millis(100), Duration::from_secs(30)),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn test_clamp_deadline_never_extends() {
        // TD-2026-07-04 security property: the header (max 5 min) can never
        // extend server-side work beyond the global operation timeout.
        assert_eq!(
            clamp_deadline(Duration::from_secs(300), Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            clamp_deadline(Duration::from_secs(30), Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn test_backoff_first_attempt_is_base_delay() {
        // Zero jitter offset happens at jitter_unit = 0.5
        assert_eq!(backoff_delay_ms(1, 1000, 30_000, 0.5), 1000);
    }

    #[test]
    fn test_backoff_grows_exponentially() {
        assert_eq!(backoff_delay_ms(2, 1000, 30_000, 0.5), 2000);
        assert_eq!(backoff_delay_ms(3, 1000, 30_000, 0.5), 4000);
        assert_eq!(backoff_delay_ms(4, 1000, 30_000, 0.5), 8000);
    }

    #[test]
    fn test_backoff_never_exceeds_max_even_with_max_jitter() {
        // jitter_unit ~1.0 gives the maximum positive jitter; the cap is
        // applied after jitter so the delay must not exceed max_ms.
        for attempt in 1..=100 {
            let delay = backoff_delay_ms(attempt, 1000, 30_000, 0.999_999);
            assert!(
                delay <= 30_000,
                "attempt {} produced delay {} > max",
                attempt,
                delay
            );
        }
    }

    #[test]
    fn test_backoff_respects_minimum_floor() {
        // Tiny base with maximum negative jitter must not go below the floor.
        let delay = backoff_delay_ms(1, 1, 30_000, 0.0);
        assert!(delay >= 100, "delay {} below MIN_RECONNECT_DELAY_MS", delay);
    }

    #[test]
    fn test_backoff_max_below_floor_collapses_to_max() {
        // When the configured max is below MIN_RECONNECT_DELAY_MS, the max
        // wins (the floor must never raise a delay above the configured cap).
        assert_eq!(backoff_delay_ms(1, 1000, 50, 0.5), 50);
        assert_eq!(backoff_delay_ms(10, 1000, 50, 0.999_999), 50);
    }

    #[test]
    fn test_backoff_zero_max_yields_zero_delay() {
        // Degenerate but explicit: RECONNECT_MAX_DELAY_MS=0 produces
        // zero-delay retries (no panic, clamp floor collapses to 0).
        assert_eq!(backoff_delay_ms(1, 1000, 0, 0.5), 0);
        assert_eq!(backoff_delay_ms(100, 1000, 0, 0.0), 0);
    }

    #[test]
    fn test_backoff_does_not_overflow_at_huge_attempt_counts() {
        // Infinite retries are the default; attempt counts far past the
        // overflow point (~attempt 56 with base 1000) must stay clamped.
        for attempt in [56, 64, 1000, u32::MAX] {
            let delay = backoff_delay_ms(attempt, 1000, 30_000, 0.999_999);
            assert!(
                (100..=30_000).contains(&delay),
                "attempt {attempt} -> {delay}"
            );
        }
    }
}
