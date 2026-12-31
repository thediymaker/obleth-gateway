//! Async usage/telemetry ledger writer (ClickHouse) with a local WAL fallback.
//!
//! The request hot path calls [`TelemetrySink::record`], which is a non-blocking
//! channel send — it never awaits ClickHouse. A background task batches rows and
//! inserts them. If ClickHouse is unavailable, batches always spill (regardless of
//! `OBLETH_FAIL_OPEN`) to a local write-ahead log and are replayed once it recovers,
//! so the user's request is never blocked by the ledger.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clickhouse::{Client, Row};
use obleth_config::{KeyRejection, KeyRejectionReason, UsageRecord};
use serde::{Deserialize, Serialize};
mod wal;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const BATCH_MAX: usize = 500;
/// WAL replay keeps its own one-second cadence, independent of the flush
/// interval, so a long flush interval doesn't slow recovery after an outage.
/// Replay batches are already large (up to 1 MiB of rows each).
const REPLAY_INTERVAL: Duration = Duration::from_secs(1);
/// Bound on the reachability probe that precedes schema setup: the ClickHouse
/// client has no connect timeout, and a blackholed host would otherwise hang
/// boot (or the flusher) for the OS TCP timeout.
const SCHEMA_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// `usage_meta` key recording that `usage_daily` has been reconciled with the
/// raw ledger; `{ROLLUP_RECONCILED}_{YYYYMM}` records each month done.
const ROLLUP_RECONCILED: &str = "rollup_reconciled_v1";
/// `usage_meta` key under which replicas elect the one that reconciles.
const ROLLUP_RECONCILE_CLAIM: &str = "rollup_reconcile_claim_v1";
/// How long a claimant waits for concurrent claims to become visible.
const CLAIM_SETTLE: Duration = Duration::from_secs(2);
/// A claim not renewed for this long belongs to a replica that stopped.
const CLAIM_LEASE: Duration = Duration::from_secs(300);
/// Upper bound on `TelemetrySink::shutdown` draining both flushers and
/// replaying what the WAL holds.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
/// A failing schema setup retries with backoff; cap how often that repeats
/// as a `warn!` so a down/misconfigured ClickHouse doesn't spam the log,
/// while still keeping it visible at the default log level.
const SCHEMA_WARN_INTERVAL: Duration = Duration::from_secs(60);
/// Consecutive schema-setup failures after which we escalate once to
/// `error!`. Failing this persistently is much more likely a configuration
/// problem (bad grants, DDL the user can't run) than a transient outage.
const SCHEMA_FAILURE_ALERT_THRESHOLD: u64 = 10;
/// Days a client address and User-Agent are kept on a ledger row, unless
/// `OBLETH_CLIENT_IP_RETENTION_DAYS` says otherwise. The rest of the row,
/// country included, stays as long as the row does.
pub const DEFAULT_CLIENT_IP_RETENTION_DAYS: u32 = 90;
/// `usage_meta` key recording the client address retention the column TTLs
/// were last set to, so a changed setting is applied once, not on every boot.
const CLIENT_IP_TTL_META: &str = "client_ip_ttl_days";
/// `usage_meta` key recording that `key_network_seen` has been seeded from
/// the addresses the ledger still holds.
const KEY_NETWORK_SEEN_MARKER: &str = "key_network_seen_v1";

/// `usage_meta` key recording that `key_rejections` has its table TTL.
const KEY_REJECTIONS_TTL_MARKER: &str = "key_rejections_ttl_v1";

/// How long refused key uses are kept: above the longest window any reader
/// asks for (31 days).
const KEY_REJECTIONS_TTL_DAYS: u32 = 35;
/// Refused uses of one key from one address for one reason are folded into
/// one `key_rejections` row per window of this length.
pub const REJECTION_WINDOW: Duration = Duration::from_secs(10);
/// Distinct (key, address, reason) rows held per window. A flood from more
/// addresses than this within one window is counted, not stored.
const REJECTION_WINDOW_MAX_ROWS: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("clickhouse: {0}")]
    Click(#[from] clickhouse::error::Error),
    #[error("invalid clickhouse database name: {0:?}")]
    InvalidDatabase(String),
    #[error("clickhouse insert timed out")]
    InsertTimeout,
    #[error("clickhouse did not answer within {0:?}")]
    Unreachable(Duration),
}

/// Borrowed ClickHouse row mirror of [`UsageRecord`], so a batch insert
/// serializes straight from the buffered records instead of cloning every
/// string field per row.
#[derive(Debug, Row, Serialize)]
struct UsageRow<'a> {
    #[serde(with = "clickhouse::serde::uuid")]
    request_id: Uuid,
    #[serde(with = "clickhouse::serde::uuid")]
    tenant_id: Uuid,
    #[serde(with = "clickhouse::serde::uuid")]
    key_id: Uuid,
    model: &'a str,
    admission: &'a str,
    weight: i64,
    input_tokens: u32,
    output_tokens: u32,
    cached_input_tokens: u32,
    estimated_tokens: u32,
    queue_wait_ms: u32,
    wait_estimate_ms: u32,
    ttft_ms: u32,
    total_ms: u32,
    status_code: u16,
    cache_status: &'a str,
    cost_usd: f64,
    energy_wh: f64,
    energy_cost_usd: f64,
    co2_g: f64,
    ts_ms: i64,
    session_id: &'a str,
    session_id_source: &'a str,
    request_type: &'a str,
    device_id: &'a str,
    end_user: &'a str,
    #[serde(with = "clickhouse::serde::uuid")]
    parent_request_id: Uuid,
    model_variant: &'a str,
    reasoning_effort: &'a str,
    reasoning_effort_requested: &'a str,
    model_family: &'a str,
    key_name: &'a str,
    tenant_name: &'a str,
    streamed: bool,
    error_class: &'a str,
    error_reason: &'a str,
    client_ip: &'a str,
    client_network: &'a str,
    client_country: &'a str,
    user_agent: &'a str,
}

impl<'a> From<&'a UsageRecord> for UsageRow<'a> {
    fn from(r: &'a UsageRecord) -> Self {
        UsageRow {
            request_id: r.request_id,
            tenant_id: r.tenant_id,
            key_id: r.key_id,
            model: &r.model,
            admission: &r.admission,
            weight: r.weight,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            cached_input_tokens: r.cached_input_tokens,
            estimated_tokens: r.estimated_tokens,
            queue_wait_ms: r.queue_wait_ms,
            wait_estimate_ms: r.wait_estimate_ms,
            ttft_ms: r.ttft_ms,
            total_ms: r.total_ms,
            status_code: r.status_code,
            cache_status: &r.cache_status,
            cost_usd: finite_or_zero(r.cost_usd),
            energy_wh: finite_or_zero(r.energy_wh),
            energy_cost_usd: finite_or_zero(r.energy_cost_usd),
            co2_g: finite_or_zero(r.co2_g),
            ts_ms: r.ts_ms,
            session_id: &r.session_id,
            session_id_source: &r.session_id_source,
            request_type: &r.request_type,
            device_id: &r.device_id,
            end_user: &r.end_user,
            parent_request_id: r.parent_request_id,
            model_variant: &r.model_variant,
            reasoning_effort: &r.reasoning_effort,
            reasoning_effort_requested: &r.reasoning_effort_requested,
            model_family: &r.model_family,
            key_name: &r.key_name,
            tenant_name: &r.tenant_name,
            streamed: r.streamed,
            error_class: &r.error_class,
            error_reason: &r.error_reason,
            client_ip: &r.client_ip,
            client_network: &r.client_network,
            client_country: &r.client_country,
            user_agent: &r.user_agent,
        }
    }
}

/// One NaN in `usage` turns every `sum()` over it, including the permanent
/// `usage_daily` rollup, into NaN.
fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// Stable across processes so a batch replayed from the WAL carries the same
/// `insert_deduplication_token` as the insert that timed out, whether or not
/// ClickHouse committed it.
fn dedup_token(batch: &[UsageRecord]) -> String {
    // FNV-1a: std's hashers are not guaranteed stable across Rust releases.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for record in batch {
        for byte in record.request_id.as_bytes() {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("usage-{}-{hash:016x}", batch.len())
}

/// Public record type that the proxy constructs for each span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanRecord {
    pub request_id: uuid::Uuid,
    pub span_name: String,
    pub parent_span: String,
    pub start_ms: i64,
    pub duration_ms: u32,
    pub status: String,
    pub attributes: String,
    pub session_id: String,
    pub session_id_source: String,
}

/// Borrowed ClickHouse row mirror of [`SpanRecord`] for batch insert.
#[derive(Debug, Row, Serialize)]
struct SpanRow<'a> {
    #[serde(with = "clickhouse::serde::uuid")]
    request_id: uuid::Uuid,
    span_name: &'a str,
    parent_span: &'a str,
    start_ms: i64,
    duration_ms: u32,
    status: &'a str,
    attributes: &'a str,
    session_id: &'a str,
    session_id_source: &'a str,
}

impl<'a> From<&'a SpanRecord> for SpanRow<'a> {
    fn from(r: &'a SpanRecord) -> Self {
        SpanRow {
            request_id: r.request_id,
            span_name: &r.span_name,
            parent_span: &r.parent_span,
            start_ms: r.start_ms,
            duration_ms: r.duration_ms,
            status: &r.status,
            attributes: &r.attributes,
            session_id: &r.session_id,
            session_id_source: &r.session_id_source,
        }
    }
}

/// The three kinds of row the sink writes, as the loss ledger names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Usage,
    Spans,
    Rejections,
}

impl Stream {
    pub fn name(self) -> &'static str {
        match self {
            Stream::Usage => "usage",
            Stream::Spans => "spans",
            Stream::Rejections => "rejections",
        }
    }
}

/// What became of a row that did not reach ClickHouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Lost: a full channel, no schema, a failed insert, or a refused spill.
    Dropped,
    /// Written to the WAL, to be replayed when ClickHouse is back (usage only).
    Spilled,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Dropped => "dropped",
            Outcome::Spilled => "spilled",
        }
    }
}

/// What became of the rows each stream was given, counted the same way by all
/// three flushers, so one exported counter says whether a replica is losing
/// or spilling accounting rows and which kind.
#[derive(Debug, Default)]
pub struct TelemetryStats {
    /// Usage rows accepted onto the channel.
    pub recorded: AtomicU64,
    usage_dropped: AtomicU64,
    usage_spilled: AtomicU64,
    spans_dropped: AtomicU64,
    rejections_dropped: AtomicU64,
    /// Unix milliseconds at which the oldest spill still waiting for replay
    /// was written; 0 when nothing waits.
    oldest_spill_ms: AtomicU64,
    /// Set when the last write to the WAL directory failed.
    wal_unwritable: AtomicBool,
}

impl TelemetryStats {
    /// Every (stream, outcome) the ledger keeps, in export order.
    pub const LOSSES: [(Stream, Outcome); 4] = [
        (Stream::Usage, Outcome::Dropped),
        (Stream::Usage, Outcome::Spilled),
        (Stream::Spans, Outcome::Dropped),
        (Stream::Rejections, Outcome::Dropped),
    ];

    fn cell(&self, stream: Stream, outcome: Outcome) -> &AtomicU64 {
        match (stream, outcome) {
            (Stream::Usage, Outcome::Dropped) => &self.usage_dropped,
            (Stream::Usage, Outcome::Spilled) => &self.usage_spilled,
            (Stream::Spans, _) => &self.spans_dropped,
            (Stream::Rejections, _) => &self.rejections_dropped,
        }
    }

    /// `rows` of `stream` met `outcome`. Spans and rejections never spill, so
    /// for them every outcome counts as dropped.
    pub fn lose(&self, stream: Stream, outcome: Outcome, rows: u64) {
        self.cell(stream, outcome)
            .fetch_add(rows, Ordering::Relaxed);
    }

    pub fn lost(&self, stream: Stream, outcome: Outcome) -> u64 {
        self.cell(stream, outcome).load(Ordering::Relaxed)
    }

    /// How long the oldest spill still waiting for replay has waited, as of
    /// the flusher's last look (about once a second); zero when none waits.
    pub fn oldest_spill_age(&self) -> Duration {
        match self.oldest_spill_ms.load(Ordering::Relaxed) {
            0 => Duration::ZERO,
            ms => SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_sub(Duration::from_millis(ms)),
        }
    }

    /// Whether usage can be spilled: false when the write test at startup, or
    /// the last spill since, failed.
    pub fn wal_writable(&self) -> bool {
        !self.wal_unwritable.load(Ordering::Relaxed)
    }

    fn set_wal_writable(&self, writable: bool) {
        self.wal_unwritable.store(!writable, Ordering::Relaxed);
    }

    fn set_oldest_spill(&self, written: Option<SystemTime>) {
        let ms = written.map_or(0, |at| {
            at.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(1, |since| (since.as_millis() as u64).max(1))
        });
        self.oldest_spill_ms.store(ms, Ordering::Relaxed);
    }

    /// Every ledger cell with its running total, for export as a counter.
    pub fn losses(&self) -> impl Iterator<Item = (Stream, Outcome, u64)> + '_ {
        Self::LOSSES
            .into_iter()
            .map(|(stream, outcome)| (stream, outcome, self.lost(stream, outcome)))
    }
}

/// Cloneable handle used by the data plane to emit usage records.
#[derive(Clone)]
pub struct TelemetrySink {
    tx: mpsc::Sender<UsageRecord>,
    tx_spans: mpsc::Sender<SpanRecord>,
    /// Drain requests: each flusher empties its queue, flushes, then acks.
    drain: mpsc::Sender<oneshot::Sender<()>>,
    drain_spans: mpsc::Sender<oneshot::Sender<()>>,
    stats: Arc<TelemetryStats>,
    /// Mirrors the flusher's view of schema readiness so the caller can tell
    /// "connected, schema applied" from "up in spill mode" right after boot,
    /// without reaching into the flusher task.
    schema_ready: Arc<AtomicBool>,
    /// Refused uses of real keys, folded per window (see [`RejectionWindow`]).
    rejections: Arc<RejectionFlusher>,
}

impl TelemetrySink {
    /// Spawn the background flushers and the schema setup, without waiting
    /// for ClickHouse.
    ///
    /// The sink starts in spill mode (usage goes to the WAL, spans are
    /// dropped) while a background task applies the schema, retrying with
    /// backoff for as long as ClickHouse is unreachable or the setup fails.
    /// Once it succeeds rows are inserted directly and the spill replays.
    /// Only an invalid database name is an error.
    ///
    /// Rows are inserted every `flush_interval`, or sooner once `BATCH_MAX`
    /// are buffered. A failed insert always spills to the WAL:
    /// `OBLETH_FAIL_OPEN` governs budget admission only, and a ledger outage
    /// must never cost accounting data.
    pub async fn start(
        url: &str,
        database: &str,
        user: &str,
        password: &str,
        wal_path: &str,
        flush_interval: Duration,
    ) -> Result<Self, TelemetryError> {
        if !is_valid_identifier(database) {
            return Err(TelemetryError::InvalidDatabase(database.to_string()));
        }
        let mut schema_client = Client::default().with_url(url).with_user(user);
        if !password.is_empty() {
            schema_client = schema_client.with_password(password);
        }
        let schema_ready = Arc::new(AtomicBool::new(false));
        let setup = SchemaSetup::new(schema_client.clone(), database, &schema_ready, wal_path);
        let probed = wal::Wal::new(wal_path).probe().await;
        // The schema client stays database-less: a `database` URL parameter
        // naming a database that does not exist yet fails every statement,
        // including the `CREATE DATABASE` that would fix it.
        let sink = Self::spawn(
            schema_client.with_database(database),
            schema_ready,
            wal_path,
            flush_interval,
            setup.run(),
        );
        if let Err(e) = probed {
            sink.stats.set_wal_writable(false);
            tracing::error!(
                error = %e,
                wal_path,
                "the telemetry WAL cannot be written: usage recorded while ClickHouse is \
                 unreachable will be lost. Give the gateway's user write access to its directory"
            );
        }
        Ok(sink)
    }

    /// Spawn the flushers, and `setup`, which sets `schema_ready` once the
    /// schema is applied.
    fn spawn(
        client: Client,
        schema_ready: Arc<AtomicBool>,
        wal_path: &str,
        flush_interval: Duration,
        setup: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel(10_000);
        let (tx_spans, rx_spans) = mpsc::channel::<SpanRecord>(10_000);
        let stats = Arc::new(TelemetryStats::default());
        let flusher = Flusher {
            client: client.clone(),
            schema_ready: schema_ready.clone(),
            wal: wal::Wal::new(wal_path),
            flush_interval,
            backoff: Backoff::default(),
            replay_backoff: Backoff::default(),
            stats: stats.clone(),
        };
        let spans_flusher = SpansFlusher {
            client,
            schema_ready: schema_ready.clone(),
            flush_interval,
            stats: stats.clone(),
        };
        let rejections = Arc::new(RejectionFlusher {
            client: spans_flusher.client.clone(),
            schema_ready: schema_ready.clone(),
            window: std::sync::Mutex::new(RejectionWindow::default()),
            stats: stats.clone(),
        });
        let (drain, drain_rx) = mpsc::channel(4);
        let (drain_spans, drain_spans_rx) = mpsc::channel(4);
        let every = flusher.flush_interval;
        tokio::spawn(run_batches(
            flusher,
            rx,
            drain_rx,
            every,
            Some(REPLAY_INTERVAL),
        ));
        let every = spans_flusher.flush_interval;
        tokio::spawn(run_batches(
            spans_flusher,
            rx_spans,
            drain_spans_rx,
            every,
            None,
        ));
        tokio::spawn(rejections.clone().run());
        tokio::spawn(setup);
        TelemetrySink {
            tx,
            tx_spans,
            drain,
            drain_spans,
            stats,
            schema_ready,
            rejections,
        }
    }

    pub fn stats(&self) -> Arc<TelemetryStats> {
        self.stats.clone()
    }

    /// Whether the ClickHouse schema is applied — `false` means schema setup
    /// has not succeeded since start and usage rows are spilling to the WAL.
    pub fn schema_ready(&self) -> bool {
        self.schema_ready.load(Ordering::Acquire)
    }

    /// Wait up to `within` for the schema to be applied; true once it is.
    pub async fn wait_for_schema(&self, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while !self.schema_ready() {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    /// Non-blocking emit. Drops (and counts) the record if the buffer is full so
    /// the hot path is never stalled by the ledger.
    pub fn record(&self, record: UsageRecord) {
        match self.tx.try_send(record) {
            Ok(()) => {
                self.stats.recorded.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => self.stats.lose(Stream::Usage, Outcome::Dropped, 1),
        }
    }

    /// Non-blocking span emit. Drops (and counts) the span if the buffer is
    /// full so the hot path is never stalled by the tracer.
    pub fn record_span(&self, span: SpanRecord) {
        if self.tx_spans.try_send(span).is_err() {
            self.stats.lose(Stream::Spans, Outcome::Dropped, 1);
        }
    }

    /// Record a refused use of a real key. Never waits on ClickHouse: the
    /// refusal is folded into the current window in memory (one row per key,
    /// address and reason, with a count) and written when the window closes.
    pub fn record_rejection(&self, rejection: KeyRejection) {
        self.rejections.add(rejection);
    }

    /// Write everything recorded so far before the process exits, bounded so a
    /// wedged ledger can't hold exit. Each flusher drains its queue and runs a
    /// final flush (ClickHouse, or the WAL if the insert fails) before acking;
    /// the usage flusher then replays the WAL while ClickHouse takes it, so
    /// spill does not depend on this replica starting again with the same
    /// disk. `record` keeps working afterwards; the flushers keep running.
    pub async fn shutdown(&self) {
        let drain = |drain: &mpsc::Sender<oneshot::Sender<()>>| {
            let drain = drain.clone();
            async move {
                let (ack, done) = oneshot::channel();
                if drain.send(ack).await.is_ok() {
                    let _ = done.await;
                }
            }
        };
        let drained = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            tokio::join!(
                drain(&self.drain),
                drain(&self.drain_spans),
                self.rejections.flush()
            );
        })
        .await;
        if drained.is_err() {
            tracing::warn!(
                timeout = ?SHUTDOWN_TIMEOUT,
                "telemetry did not finish flushing before shutdown; queued records may be \
                 lost, and spill not yet replayed stays in the WAL"
            );
        }
    }
}

/// Applies the schema in the background, retrying with backoff until it
/// succeeds, then sets `ready` and reconciles the daily rollup. Setup is
/// never cut short: its one-time seeds can take a while, and nothing waits
/// on it.
struct SchemaSetup {
    client: Client,
    database: String,
    ready: Arc<AtomicBool>,
    /// Where usage is spilling meanwhile, named when setup keeps failing.
    wal_path: String,
    /// Consecutive failures. Drives the warn rate limit and the one-time
    /// escalation to `error!`.
    failures: u64,
    last_warn: Option<tokio::time::Instant>,
}

impl SchemaSetup {
    fn new(client: Client, database: &str, ready: &Arc<AtomicBool>, wal_path: &str) -> Self {
        Self {
            client,
            database: database.to_string(),
            ready: ready.clone(),
            wal_path: wal_path.to_string(),
            failures: 0,
            last_warn: None,
        }
    }

    /// Apply the schema, then reconcile the daily rollup with the raw
    /// ledger. Rows are inserted directly as soon as the schema is applied;
    /// the reconcile only fills in history.
    async fn run(mut self) {
        let mut backoff = Backoff::default();
        while !self.attempt().await {
            backoff.fail();
            tokio::time::sleep_until(backoff.next).await;
        }
        let mut backoff = Backoff::default();
        let mut claim = Claim::new(ROLLUP_RECONCILE_CLAIM);
        let mut waits = 0u32;
        loop {
            match reconcile_rollup(&self.client, &self.database, &mut claim).await {
                Ok(true) => return,
                // Another replica is reconciling; see whether it finished.
                Ok(false) => {
                    waits += 1;
                    if waits > 1 {
                        tracing::info!(
                            waits,
                            "still waiting for another replica to reconcile usage_daily"
                        );
                    }
                    // Spread, so replicas that wait do not all look at once.
                    let spread = Uuid::new_v4().as_u128() % 60_000;
                    tokio::time::sleep(CLAIM_LEASE + Duration::from_millis(spread as u64)).await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "usage_daily reconcile failed; retrying");
                    backoff.fail();
                    tokio::time::sleep_until(backoff.next).await;
                }
            }
        }
    }

    /// One setup attempt, in a task of its own so even a panic only counts
    /// as a failed attempt. True once the schema is applied.
    async fn attempt(&mut self) -> bool {
        let (client, database) = (self.client.clone(), self.database.clone());
        let error = match tokio::spawn(async move { apply_schema(&client, &database).await }).await
        {
            Ok(Ok(())) => {
                self.ready.store(true, Ordering::Release);
                tracing::info!("clickhouse schema applied; leaving telemetry spill mode");
                return true;
            }
            Ok(Err(e)) => e.to_string(),
            Err(e) => format!("schema setup task failed: {e}"),
        };
        self.failures += 1;
        let now = tokio::time::Instant::now();
        let should_warn = match self.last_warn {
            Some(last) => now.saturating_duration_since(last) >= SCHEMA_WARN_INTERVAL,
            None => true,
        };
        if should_warn {
            self.last_warn = Some(now);
            tracing::warn!(
                error = %error,
                attempts = self.failures,
                "clickhouse schema setup failing; usage rows spill to the WAL meanwhile"
            );
        } else {
            tracing::debug!(error = %error, attempts = self.failures, "clickhouse schema setup still failing");
        }
        if self.failures == SCHEMA_FAILURE_ALERT_THRESHOLD {
            tracing::error!(
                attempts = self.failures,
                wal_path = %self.wal_path,
                "clickhouse schema setup failing for {} attempts; usage rows are spilling to {}",
                self.failures,
                self.wal_path
            );
        }
        false
    }
}

struct Flusher {
    client: Client,
    /// Set by [`SchemaSetup`]; until then every row spills.
    schema_ready: Arc<AtomicBool>,
    wal: wal::Wal,
    flush_interval: Duration,
    backoff: Backoff,
    replay_backoff: Backoff,
    stats: Arc<TelemetryStats>,
}

impl BatchSink for Flusher {
    type Item = UsageRecord;

    async fn flush(&mut self, buf: &mut Vec<UsageRecord>) {
        Flusher::flush(self, buf).await;
    }

    async fn side_work(&mut self) {
        // Spill left by a previous run goes back to ClickHouse.
        self.replay_wal().await;
        self.note_oldest_spill().await;
    }

    async fn finish(&mut self) {
        while self.replay_wal().await {}
        self.note_oldest_spill().await;
    }
}

impl Flusher {
    /// Insert, or spill to the WAL on any failure, in batches the WAL can hold
    /// whole (see [`wal::batches`]). Records are dropped only when the WAL
    /// refuses them: at its disk or segment cap, or a single record larger
    /// than a replay batch.
    async fn flush(&mut self, buf: &mut Vec<UsageRecord>) {
        if buf.is_empty() {
            return;
        }
        let mut records = std::mem::take(buf);
        for batch in wal::batches(&records) {
            if !self.clickhouse_ready() {
                self.write_wal(batch).await;
                continue;
            }
            match self.insert(batch).await {
                Ok(()) => self.backoff.reset(),
                Err(e) => {
                    self.backoff.fail();
                    tracing::warn!(error = %e, count = batch.len(), "clickhouse insert failed");
                    self.write_wal(batch).await;
                }
            }
        }
        records.clear();
        *buf = records;
    }

    /// False while backing off, or until schema setup has succeeded.
    fn clickhouse_ready(&self) -> bool {
        self.backoff.ready() && self.schema_ready.load(Ordering::Acquire)
    }

    async fn insert(&self, batch: &[UsageRecord]) -> Result<(), TelemetryError> {
        let insert = self
            .client
            .insert("usage")?
            .with_option("insert_deduplication_token", dedup_token(batch))
            // Without this the rollup view still fires for a block that
            // `usage` discarded as a duplicate, double-counting usage_daily.
            .with_option("deduplicate_blocks_in_dependent_materialized_views", "1");
        insert_rows(insert, batch, UsageRow::from).await
    }

    async fn write_wal(&self, batch: &[UsageRecord]) {
        let written = self.wal.append(batch).await;
        self.stats.set_wal_writable(written.is_ok());
        match written {
            Ok(()) => self
                .stats
                .lose(Stream::Usage, Outcome::Spilled, batch.len() as u64),
            Err(e) => {
                self.stats
                    .lose(Stream::Usage, Outcome::Dropped, batch.len() as u64);
                tracing::error!(error = %e, count = batch.len(), "telemetry WAL spill failed; records dropped");
            }
        }
    }

    /// Replay one WAL batch; true when one was replayed and checkpointed.
    async fn replay_wal(&mut self) -> bool {
        if !self.replay_backoff.ready() || !self.clickhouse_ready() {
            return false;
        }
        let batch = match self.wal.next_batch().await {
            Ok(Some(batch)) => batch,
            Ok(None) => return false,
            Err(e) => {
                self.replay_backoff.fail();
                tracing::error!(error = %e, "telemetry WAL read failed; retaining spill");
                return false;
            }
        };
        if !batch.records.is_empty() {
            if let Err(e) = self.insert(&batch.records).await {
                self.backoff.fail();
                tracing::warn!(error = %e, "telemetry WAL replay failed");
                return false;
            }
        }
        match self.wal.commit(&batch).await {
            Ok(()) => {
                self.backoff.reset();
                self.replay_backoff.reset();
                tracing::info!(count = batch.records.len(), "replayed telemetry WAL batch");
                true
            }
            Err(e) => {
                self.replay_backoff.fail();
                tracing::error!(error = %e, "telemetry WAL checkpoint failed; batch may replay again");
                false
            }
        }
    }

    /// Record in the stats when the oldest spill still waiting was written.
    async fn note_oldest_spill(&self) {
        match self.wal.oldest().await {
            Ok(written) => self.stats.set_oldest_spill(written),
            Err(e) => tracing::debug!(error = %e, "could not read the telemetry WAL's age"),
        }
    }
}

struct Backoff {
    next: tokio::time::Instant,
    delay: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: tokio::time::Instant::now(),
            delay: Duration::from_secs(1),
        }
    }
}

impl Backoff {
    fn ready(&self) -> bool {
        tokio::time::Instant::now() >= self.next
    }
    fn reset(&mut self) {
        *self = Self::default();
    }
    fn fail(&mut self) {
        self.next = tokio::time::Instant::now() + self.delay;
        self.delay = (self.delay * 2).min(Duration::from_secs(60));
    }
}

/// Refusals of real keys gathered over one [`REJECTION_WINDOW`]: at most
/// one row per (key, client address, reason), whose `count` grows with each
/// repeat. A client hammering a disabled key therefore costs one map update
/// per request and one ledger row per window, never a row per request.
#[derive(Default)]
struct RejectionWindow {
    rows: std::collections::HashMap<(Uuid, String, KeyRejectionReason), KeyRejection>,
    /// Refusals not stored because the window was already full.
    overflow: u64,
}

impl RejectionWindow {
    fn add(&mut self, rejection: KeyRejection) {
        let id = (
            rejection.key_id,
            rejection.client_ip.clone(),
            rejection.reason,
        );
        if let Some(row) = self.rows.get_mut(&id) {
            row.count = row.count.saturating_add(rejection.count.max(1));
            return;
        }
        if self.rows.len() >= REJECTION_WINDOW_MAX_ROWS {
            self.overflow = self.overflow.saturating_add(rejection.count.max(1));
            return;
        }
        let mut rejection = rejection;
        rejection.count = rejection.count.max(1);
        self.rows.insert(id, rejection);
    }

    /// The window's rows, oldest first, leaving it empty.
    fn take(&mut self) -> (Vec<KeyRejection>, u64) {
        let mut rows: Vec<KeyRejection> = self.rows.drain().map(|(_, r)| r).collect();
        rows.sort_by_key(|r| r.ts_ms);
        (rows, std::mem::take(&mut self.overflow))
    }
}

/// Borrowed ClickHouse row mirror of [`KeyRejection`].
#[derive(Debug, Row, Serialize)]
struct KeyRejectionRow<'a> {
    ts_ms: i64,
    #[serde(with = "clickhouse::serde::uuid")]
    key_id: Uuid,
    key_name: &'a str,
    #[serde(with = "clickhouse::serde::uuid")]
    tenant_id: Uuid,
    tenant_name: &'a str,
    reason: &'a str,
    client_ip: &'a str,
    client_country: &'a str,
    user_agent: &'a str,
    path: &'a str,
    count: u64,
}

impl<'a> From<&'a KeyRejection> for KeyRejectionRow<'a> {
    fn from(r: &'a KeyRejection) -> Self {
        KeyRejectionRow {
            ts_ms: r.ts_ms,
            key_id: r.key_id,
            key_name: &r.key_name,
            tenant_id: r.tenant_id,
            tenant_name: &r.tenant_name,
            reason: r.reason.as_str(),
            client_ip: &r.client_ip,
            client_country: &r.client_country,
            user_agent: &r.user_agent,
            path: &r.path,
            count: r.count,
        }
    }
}

/// Writes each closed [`RejectionWindow`] to `key_rejections`. Like spans,
/// these rows are best effort: a failed insert is logged and dropped, never
/// retried in the request path.
struct RejectionFlusher {
    client: Client,
    schema_ready: Arc<AtomicBool>,
    window: std::sync::Mutex<RejectionWindow>,
    stats: Arc<TelemetryStats>,
}

impl RejectionFlusher {
    fn add(&self, rejection: KeyRejection) {
        // Never held across an await; a poisoned lock still holds a usable map.
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        window.add(rejection);
    }

    async fn run(self: Arc<Self>) {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + REJECTION_WINDOW,
            REJECTION_WINDOW,
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.flush().await;
        }
    }

    async fn flush(&self) {
        let (rows, overflow) = {
            let mut window = self
                .window
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            window.take()
        };
        if overflow > 0 {
            tracing::warn!(
                overflow,
                "refused key uses from too many addresses in one window; some were counted but not recorded"
            );
        }
        if rows.is_empty() {
            return;
        }
        if !self.schema_ready.load(Ordering::Acquire) {
            self.stats
                .lose(Stream::Rejections, Outcome::Dropped, rows.len() as u64);
            tracing::debug!(
                count = rows.len(),
                "key rejections dropped; clickhouse schema not ready"
            );
            return;
        }
        let inserted = match self.client.insert("key_rejections") {
            Ok(ins) => insert_rows(ins, &rows, KeyRejectionRow::from).await,
            Err(e) => Err(e.into()),
        };
        match inserted {
            Ok(()) => return,
            Err(e) => {
                tracing::warn!(error = %e, count = rows.len(), "key rejections insert failed")
            }
        }
        self.stats
            .lose(Stream::Rejections, Outcome::Dropped, rows.len() as u64);
    }
}

/// Days client addresses and User-Agents are kept on ledger rows:
/// `OBLETH_CLIENT_IP_RETENTION_DAYS`, else [`DEFAULT_CLIENT_IP_RETENTION_DAYS`].
/// Clamped to 1..=3650 days.
pub fn client_ip_retention_days() -> u32 {
    parse_retention_days(
        std::env::var("OBLETH_CLIENT_IP_RETENTION_DAYS")
            .ok()
            .as_deref(),
    )
}

fn parse_retention_days(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .map(|d| d.clamp(1, 3650))
        .unwrap_or(DEFAULT_CLIENT_IP_RETENTION_DAYS)
}

/// The column TTL clause that expires a client-identifying column `days`
/// after its row was written. Only the column is cleared (to its default,
/// `''`); the row stays.
fn client_ip_ttl(days: u32) -> String {
    format!("TTL toDate(fromUnixTimestamp64Milli(ts_ms)) + INTERVAL {days} DAY")
}

/// `key_network_seen`'s row TTL: a key and network last seen together longer
/// ago than client addresses are kept.
fn key_network_ttl(days: u32) -> String {
    format!("TTL toDate(fromUnixTimestamp64Milli(last_seen_ms)) + INTERVAL {days} DAY")
}

struct SpansFlusher {
    client: Client,
    schema_ready: Arc<AtomicBool>,
    flush_interval: Duration,
    stats: Arc<TelemetryStats>,
}

impl BatchSink for SpansFlusher {
    type Item = SpanRecord;

    async fn flush(&mut self, buf: &mut Vec<SpanRecord>) {
        SpansFlusher::flush(self, buf).await;
    }
}

impl SpansFlusher {
    async fn flush(&self, buf: &mut Vec<SpanRecord>) {
        if buf.is_empty() {
            return;
        }
        let batch = std::mem::take(buf);
        let count = batch.len();
        // Spans are disposable; without a schema the insert can only fail.
        if !self.schema_ready.load(Ordering::Acquire) {
            self.stats
                .lose(Stream::Spans, Outcome::Dropped, count as u64);
            tracing::debug!(count, "spans dropped; clickhouse schema not ready");
            return;
        }
        if let Err(e) = self.insert(&batch).await {
            self.stats
                .lose(Stream::Spans, Outcome::Dropped, count as u64);
            tracing::warn!(error = %e, count, "spans insert failed");
        } else {
            tracing::debug!(count, "spans flushed to ClickHouse");
        }
    }

    async fn insert(&self, batch: &[SpanRecord]) -> Result<(), TelemetryError> {
        let insert = self.client.insert("spans")?;
        insert_rows(insert, batch, SpanRow::from).await
    }
}

/// How long one batch insert may take before it counts as failed (and, for
/// usage, spills to the WAL).
const INSERT_TIMEOUT: Duration = Duration::from_secs(5);

/// Write each of `items` as `row(item)` through `insert` and finish it,
/// within [`INSERT_TIMEOUT`].
async fn insert_rows<'a, R: Sync, T>(
    mut insert: clickhouse::insert::Insert<T>,
    items: &'a [R],
    row: fn(&'a R) -> T,
) -> Result<(), TelemetryError>
where
    T: Row + Serialize,
{
    tokio::time::timeout(INSERT_TIMEOUT, async move {
        for item in items {
            insert.write(&row(item)).await?;
        }
        insert.end().await?;
        Ok(())
    })
    .await
    .map_err(|_| TelemetryError::InsertTimeout)?
}

/// A stream of rows written out in batches by [`run_batches`].
trait BatchSink: Send {
    type Item: Send;

    /// Write out `buf` (left empty).
    fn flush(&mut self, buf: &mut Vec<Self::Item>) -> impl std::future::Future<Output = ()> + Send;

    /// Work on its own timer ([`run_batches`]'s `side_every`); none by default.
    fn side_work(&mut self) -> impl std::future::Future<Output = ()> + Send {
        async {}
    }

    /// Work done after the final flush of a drain, before it is answered;
    /// none by default.
    fn finish(&mut self) -> impl std::future::Future<Output = ()> + Send {
        async {}
    }
}

/// Collect rows from `rx` and flush them every `flush_every` (the first one
/// interval after start), or as soon as [`BATCH_MAX`] are buffered. A
/// message on `drain` flushes everything queued before it, runs the sink's
/// finishing work, and is then answered; a closed `rx` flushes and ends. With `side_every`, the sink's
/// side work runs on that timer from the start.
async fn run_batches<S: BatchSink>(
    mut sink: S,
    mut rx: mpsc::Receiver<S::Item>,
    mut drain: mpsc::Receiver<oneshot::Sender<()>>,
    flush_every: Duration,
    side_every: Option<Duration>,
) {
    let mut buf: Vec<S::Item> = Vec::with_capacity(BATCH_MAX);
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + flush_every, flush_every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut side = side_every.map(|every| {
        let mut t = tokio::time::interval(every);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        t
    });
    loop {
        let side_tick = async {
            match side.as_mut() {
                Some(t) => {
                    t.tick().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            Some(ack) = drain.recv() => {
                // Everything sent before the drain request is already queued.
                while let Ok(rec) = rx.try_recv() {
                    buf.push(rec);
                    if buf.len() >= BATCH_MAX {
                        sink.flush(&mut buf).await;
                    }
                }
                sink.flush(&mut buf).await;
                sink.finish().await;
                let _ = ack.send(());
            }
            maybe = rx.recv() => match maybe {
                Some(rec) => {
                    buf.push(rec);
                    if buf.len() >= BATCH_MAX {
                        sink.flush(&mut buf).await;
                    }
                }
                None => {
                    sink.flush(&mut buf).await;
                    break;
                }
            },
            _ = ticker.tick() => sink.flush(&mut buf).await,
            _ = side_tick => sink.side_work().await,
        }
    }
}

/// The ClickHouse tests run against, from `OBLETH_TEST_CLICKHOUSE_URL`.
/// Without it a test skips and says so on stderr (past the test harness's
/// capture), unless `OBLETH_TEST_REQUIRE_CLICKHOUSE=1`, as in CI, where a
/// missing server fails the test instead of letting it pass unchecked.
#[doc(hidden)]
pub fn test_clickhouse_url() -> Option<String> {
    use std::io::Write;
    if let Ok(url) = std::env::var("OBLETH_TEST_CLICKHOUSE_URL") {
        if !url.is_empty() {
            return Some(url);
        }
    }
    assert!(
        std::env::var("OBLETH_TEST_REQUIRE_CLICKHOUSE").as_deref() != Ok("1"),
        "OBLETH_TEST_REQUIRE_CLICKHOUSE=1 but OBLETH_TEST_CLICKHOUSE_URL is not set"
    );
    let test = std::thread::current().name().unwrap_or("test").to_string();
    let _ = writeln!(
        std::io::stderr(),
        "skipping {test}: set OBLETH_TEST_CLICKHOUSE_URL to run it against ClickHouse"
    );
    None
}

/// True when `name` is a safe bare SQL identifier (letters, digits, underscore,
/// not starting with a digit). Used to guard identifiers that must be string-
/// interpolated into ClickHouse DDL.
fn is_valid_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Probe reachability under a timeout, then run the schema setup, untimed:
/// its one-time seeds can take a while, and it runs in the background (see
/// [`SchemaSetup`]), so nothing waits on it.
async fn apply_schema(client: &Client, database: &str) -> Result<(), TelemetryError> {
    tokio::time::timeout(SCHEMA_PROBE_TIMEOUT, client.query("SELECT 1").execute())
        .await
        .map_err(|_| TelemetryError::Unreachable(SCHEMA_PROBE_TIMEOUT))??;
    ensure_schema(client, database).await
}

async fn ensure_schema(client: &Client, database: &str) -> Result<(), TelemetryError> {
    // The database name is interpolated directly into DDL (ClickHouse has no
    // bind-parameter support for identifiers), so reject anything that isn't a
    // plain SQL identifier as defense-in-depth even though it comes from trusted
    // config rather than user input.
    if !is_valid_identifier(database) {
        return Err(TelemetryError::InvalidDatabase(database.to_string()));
    }
    client
        .query(&format!("CREATE DATABASE IF NOT EXISTS {database}"))
        .execute()
        .await?;
    let ip_days = client_ip_retention_days();
    let ip_ttl = client_ip_ttl(ip_days);
    // Small key/value ledger for one-time schema actions shared by replicas.
    client
        .query(&format!(
            "CREATE TABLE IF NOT EXISTS {database}.usage_meta (
                key String,
                value String,
                updated_at DateTime64(3) DEFAULT now64(3)
            ) ENGINE = ReplacingMergeTree(updated_at)
            ORDER BY (key, value)"
        ))
        .execute()
        .await?;
    client
        .query(&usage_ddl(database, &ip_ttl))
        .execute()
        .await?;
    // Tables from before a column or the index existed get them in one ALTER,
    // once per schema version: every boot after that skips it.
    let usage_marker = format!("usage_schema_v{USAGE_SCHEMA_VERSION}");
    if meta_count(client, database, &usage_marker).await? == 0 {
        client
            .query(&usage_alter(database, &ip_ttl))
            .execute()
            .await?;
        // Required for `insert_deduplication_token` on a non-replicated
        // table: an insert that timed out after committing is replayed from
        // the WAL with the same token, and ClickHouse discards the duplicate.
        client
            .query(&format!(
                "ALTER TABLE {database}.usage MODIFY SETTING non_replicated_deduplication_window = 10000"
            ))
            .execute()
            .await?;
        meta_put(client, database, &usage_marker, "1").await?;
    }
    ensure_daily_rollup(client, database).await?;
    ensure_key_watch(client, database, ip_days).await?;
    client
        .query(&format!(
            "CREATE TABLE IF NOT EXISTS {database}.spans (
                request_id        UUID,
                span_name         LowCardinality(String),
                parent_span       String DEFAULT '',
                start_ms          Int64,
                duration_ms       UInt32,
                status            LowCardinality(String) DEFAULT 'ok',
                attributes        String DEFAULT '',
                session_id        String DEFAULT '',
                session_id_source LowCardinality(String) DEFAULT ''
            ) ENGINE = MergeTree()
            PARTITION BY toYYYYMMDD(fromUnixTimestamp64Milli(start_ms))
            ORDER BY (request_id, start_ms)
            TTL toDate(fromUnixTimestamp64Milli(start_ms)) + INTERVAL 14 DAY DELETE
            SETTINGS ttl_only_drop_parts = 1"
        ))
        .execute()
        .await?;
    let spans_marker = format!("spans_schema_v{SPANS_SCHEMA_VERSION}");
    if meta_count(client, database, &spans_marker).await? == 0 {
        // Tables from before conversation ids were tracked; and, for tables
        // created before the setting, a day's partition expires whole, so its
        // parts are dropped instead of rewritten row by row (metadata only).
        for alter in [
            format!(
                "ALTER TABLE {database}.spans \
                 ADD COLUMN IF NOT EXISTS session_id String DEFAULT '', \
                 ADD COLUMN IF NOT EXISTS session_id_source LowCardinality(String) DEFAULT ''"
            ),
            format!("ALTER TABLE {database}.spans MODIFY SETTING ttl_only_drop_parts = 1"),
        ] {
            client.query(&alter).execute().await?;
        }
        meta_put(client, database, &spans_marker, "1").await?;
    }
    Ok(())
}

/// The `usage` table's columns, in order: name, then type and default.
/// `{ip_ttl}` stands for the client address retention's column TTL. A column
/// marked `later` was added after the table's first release, so older tables
/// get it by `ALTER` (see [`usage_alter`]). Changing this list means raising
/// [`USAGE_SCHEMA_VERSION`] (a test holds the two together).
const USAGE_COLUMNS: &[(&str, &str, bool)] = &[
    ("request_id", "UUID", false),
    ("tenant_id", "UUID", false),
    ("key_id", "UUID", false),
    ("model", "String", false),
    ("admission", "LowCardinality(String)", false),
    ("weight", "Int64", false),
    ("input_tokens", "UInt32", false),
    ("output_tokens", "UInt32", false),
    ("cached_input_tokens", "UInt32 DEFAULT 0", true),
    ("estimated_tokens", "UInt32", false),
    ("queue_wait_ms", "UInt32", false),
    ("wait_estimate_ms", "UInt32 DEFAULT 0", true),
    ("ttft_ms", "UInt32", false),
    ("total_ms", "UInt32", false),
    ("status_code", "UInt16", false),
    ("cache_status", "LowCardinality(String) DEFAULT 'off'", true),
    ("cost_usd", "Float64 DEFAULT 0", true),
    ("energy_wh", "Float64 DEFAULT 0", true),
    ("energy_cost_usd", "Float64 DEFAULT 0", true),
    ("co2_g", "Float64 DEFAULT 0", true),
    ("ts_ms", "Int64", false),
    ("session_id", "String DEFAULT ''", true),
    (
        "session_id_source",
        "LowCardinality(String) DEFAULT ''",
        true,
    ),
    ("request_type", "LowCardinality(String) DEFAULT ''", true),
    ("device_id", "String DEFAULT ''", true),
    ("end_user", "String DEFAULT ''", true),
    (
        "parent_request_id",
        "UUID DEFAULT toUUID('00000000-0000-0000-0000-000000000000')",
        true,
    ),
    ("model_variant", "String DEFAULT ''", true),
    (
        "reasoning_effort",
        "LowCardinality(String) DEFAULT ''",
        true,
    ),
    (
        "reasoning_effort_requested",
        "LowCardinality(String) DEFAULT ''",
        true,
    ),
    ("model_family", "String DEFAULT ''", true),
    ("key_name", "String DEFAULT ''", true),
    ("tenant_name", "String DEFAULT ''", true),
    ("streamed", "Bool DEFAULT false", true),
    ("error_class", "LowCardinality(String) DEFAULT ''", true),
    ("error_reason", "String DEFAULT ''", true),
    // Where each request came from. The address, its network and the
    // User-Agent identify a person more than the rest of the row does, so
    // they expire after the client address retention (column TTL: cleared to
    // '', the row stays); the country is kept as long as the row.
    ("client_ip", "String DEFAULT '' {ip_ttl}", true),
    ("client_network", "String DEFAULT '' {ip_ttl}", true),
    ("client_country", "LowCardinality(String) DEFAULT ''", true),
    ("user_agent", "String DEFAULT '' {ip_ttl}", true),
];

/// Raise with any change to [`USAGE_COLUMNS`] or [`USAGE_TS_INDEX`], so every
/// database runs the new `ALTER` once.
const USAGE_SCHEMA_VERSION: u32 = 2;

/// Raise with any change to the `spans` ALTERs in [`ensure_schema`].
const SPANS_SCHEMA_VERSION: u32 = 1;

/// The sort key leads with tenant_id, so cross-tenant time-range reads (the
/// live request log, the usage series) cannot use the primary index; this
/// minmax skip index on ts_ms lets them skip granules outside the window.
/// Older tables get it for newly written parts only (old parts age out via
/// the retention worker; no expensive MATERIALIZE).
const USAGE_TS_INDEX: &str = "idx_ts_ms ts_ms TYPE minmax GRANULARITY 4";

fn usage_column_types(ip_ttl: &str) -> impl Iterator<Item = (&'static str, String, bool)> + '_ {
    USAGE_COLUMNS
        .iter()
        .map(move |(name, ty, later)| (*name, ty.replace("{ip_ttl}", ip_ttl), *later))
}

fn usage_ddl(database: &str, ip_ttl: &str) -> String {
    let mut ddl = format!("CREATE TABLE IF NOT EXISTS {database}.usage (\n");
    for (name, ty, _) in usage_column_types(ip_ttl) {
        ddl.push_str(&format!("    {name} {ty},\n"));
    }
    ddl.push_str(&format!(
        "    ts DateTime64(3) MATERIALIZED fromUnixTimestamp64Milli(ts_ms),\n    \
         INDEX {USAGE_TS_INDEX}\n) ENGINE = MergeTree()\nPARTITION BY toYYYYMMDD(ts)\n\
         ORDER BY (tenant_id, ts_ms)"
    ));
    ddl
}

/// One `ALTER` bringing an older `usage` table up to [`USAGE_COLUMNS`].
fn usage_alter(database: &str, ip_ttl: &str) -> String {
    let mut actions = vec![format!("ADD INDEX IF NOT EXISTS {USAGE_TS_INDEX}")];
    actions.extend(
        usage_column_types(ip_ttl)
            .filter(|(_, _, later)| *later)
            .map(|(name, ty, _)| format!("ADD COLUMN IF NOT EXISTS {name} {ty}")),
    );
    format!("ALTER TABLE {database}.usage {}", actions.join(", "))
}

/// Permanent daily rollup of the per-request `usage` ledger.
///
/// `usage` rows are pruned on a retention window (default 180 days) to bound
/// storage, but the aggregates here are kept forever: one row per
/// `day x tenant x key x model`. A ClickHouse materialized view keeps the
/// rollup current as new requests land, and [`reconcile_rollup`] fills in the
/// history the view did not see. `SummingMergeTree` collapses rows sharing
/// the sort key on merge, so summed columns stay correct.
async fn ensure_daily_rollup(client: &Client, database: &str) -> Result<(), TelemetryError> {
    let table_ddl = format!(
        "CREATE TABLE IF NOT EXISTS {database}.usage_daily (
            day Date,
            tenant_id UUID,
            key_id UUID,
            model String,
            requests UInt64,
            success_requests UInt64,
            error_requests UInt64,
            input_tokens UInt64,
            output_tokens UInt64,
            estimated_tokens UInt64,
            cache_hits UInt64,
            cache_misses UInt64,
            ttft_ms_sum UInt64,
            total_ms_sum UInt64,
            cost_usd_sum Float64,
            energy_wh_sum Float64,
            energy_cost_usd_sum Float64,
            co2_g_sum Float64,
            platform_error_requests UInt64,
            ttft_requests UInt64
        ) ENGINE = SummingMergeTree()
        PARTITION BY toYYYYMM(day)
        ORDER BY (day, tenant_id, key_id, model)"
    );
    client.query(&table_ddl).execute().await?;
    // Idempotent add for rollups created before per-request cost was frozen.
    client
        .query(&format!(
            "ALTER TABLE {database}.usage_daily ADD COLUMN IF NOT EXISTS cost_usd_sum Float64 DEFAULT 0"
        ))
        .execute()
        .await?;
    // Idempotent adds for rollups created before per-request energy was frozen.
    for col in [
        "energy_wh_sum Float64 DEFAULT 0",
        "energy_cost_usd_sum Float64 DEFAULT 0",
        "co2_g_sum Float64 DEFAULT 0",
        "platform_error_requests UInt64 DEFAULT 0",
        "ttft_requests UInt64 DEFAULT 0",
    ] {
        client
            .query(&format!(
                "ALTER TABLE {database}.usage_daily ADD COLUMN IF NOT EXISTS {col}"
            ))
            .execute()
            .await?;
    }
    // Dependent-view deduplication (see `Flusher::insert`) needs the window on
    // the view's target too. View blocks are identified by their source block,
    // not their content, so identical aggregates from different batches stay.
    client
        .query(&format!(
            "ALTER TABLE {database}.usage_daily MODIFY SETTING non_replicated_deduplication_window = 10000"
        ))
        .execute()
        .await?;

    let mv_select = format!(
        "SELECT {}
         FROM {database}.usage
         WHERE request_type != '{}'
         GROUP BY day, tenant_id, key_id, model",
        rollup_select(),
        obleth_config::BENCHMARK_REQUEST_TYPE,
    );
    // Recreate only when the stored definition differs (e.g. the success-only
    // latency sums). Every drop opens a window in which rows written by other
    // replicas never reach `usage_daily`; target rows themselves survive it.
    let unchanged = match view_matches(client, database, &mv_select).await {
        Ok(unchanged) => unchanged,
        Err(e) => {
            tracing::warn!(error = %e, "could not compare usage_daily_mv definition; recreating it");
            false
        }
    };
    if !unchanged {
        client
            .query(&format!("DROP VIEW IF EXISTS {database}.usage_daily_mv"))
            .execute()
            .await?;
        client
            .query(&format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.usage_daily_mv
                 TO {database}.usage_daily AS {mv_select}"
            ))
            .execute()
            .await?;
    }
    Ok(())
}

/// The `usage_daily` columns summed per (day, tenant, key, model), as counts.
const ROLLUP_COUNTS: [&str; 12] = [
    "requests",
    "success_requests",
    "error_requests",
    "input_tokens",
    "output_tokens",
    "estimated_tokens",
    "cache_hits",
    "cache_misses",
    "ttft_ms_sum",
    "total_ms_sum",
    "platform_error_requests",
    "ttft_requests",
];

/// The `usage_daily` columns summed per (day, tenant, key, model), as floats.
const ROLLUP_FLOATS: [&str; 4] = [
    "cost_usd_sum",
    "energy_wh_sum",
    "energy_cost_usd_sum",
    "co2_g_sum",
];

/// The aggregation projection shared by the materialized view and the
/// reconcile, so both compute identical columns from the raw ledger.
/// `total_ms_sum` is accumulated over successful (2xx/3xx) requests only, so
/// timeouts and upstream errors don't distort the average total time reported
/// per day; the read side divides it by `success_requests`. `ttft_ms_sum` and
/// `ttft_requests` cover the requests every first-token figure averages over
/// (`TTFT_OK_SQL`), and the read divides one by the other, so the daily
/// average matches the raw reads. `platform_error_requests` counts the
/// failures that were the platform's, not the caller's (see
/// `obleth_config::failure`).
fn rollup_select() -> String {
    format!(
        "
        toDate(ts) AS day,
        tenant_id,
        key_id,
        model,
        count() AS requests,
        countIf(status_code >= 200 AND status_code < 400) AS success_requests,
        countIf(status_code >= 400) AS error_requests,
        sum(input_tokens) AS input_tokens,
        sum(output_tokens) AS output_tokens,
        sum(estimated_tokens) AS estimated_tokens,
        countIf(cache_status = 'hit') AS cache_hits,
        countIf(cache_status = 'miss') AS cache_misses,
        sumIf(ttft_ms, {ttft_ok}) AS ttft_ms_sum,
        sumIf(total_ms, status_code >= 200 AND status_code < 400) AS total_ms_sum,
        sum(cost_usd) AS cost_usd_sum,
        sum(energy_wh) AS energy_wh_sum,
        sum(energy_cost_usd) AS energy_cost_usd_sum,
        sum(co2_g) AS co2_g_sum,
        countIf({class} IN {platform}) AS platform_error_requests,
        countIf({ttft_ok}) AS ttft_requests",
        class = obleth_config::EFFECTIVE_CLASS_SQL,
        platform = obleth_config::PLATFORM_CLASSES_SQL,
        ttft_ok = obleth_config::TTFT_OK_SQL,
    )
}

/// Bring `usage_daily` up to the raw ledger, once per deployment: true when
/// done (now or before), false when another replica holds the claim.
///
/// The view only sees rows inserted after it was created, so history from
/// before it (or from a window in which it was being recreated) is missing
/// from the rollup. Each month is reconciled on its own and recorded done,
/// so an interrupted run resumes where it stopped. A month is reconciled by
/// adding, per (day, tenant, key, model), what the raw ledger counts beyond
/// what the rollup already holds; running it again adds nothing, so neither
/// a retry nor the view's own rows are ever counted twice. Groups the rollup
/// holds more of than the raw ledger (days already pruned from it) are left
/// alone. Benchmark traffic never enters the rollup (see the view).
async fn reconcile_rollup(
    client: &Client,
    database: &str,
    claim: &mut Claim,
) -> Result<bool, TelemetryError> {
    if meta_count(client, database, ROLLUP_RECONCILED).await? > 0 {
        return Ok(true);
    }
    if !claim.win(client, database).await? {
        return Ok(false);
    }
    let months = client
        .query(&format!(
            "SELECT DISTINCT toYYYYMM(ts) AS month FROM {database}.usage
             WHERE request_type != ? ORDER BY month"
        ))
        .bind(obleth_config::BENCHMARK_REQUEST_TYPE)
        .fetch_all::<u32>()
        .await?;
    for month in months {
        let done = format!("{ROLLUP_RECONCILED}_{month}");
        if meta_count(client, database, &done).await? > 0 {
            continue;
        }
        reconcile_month(client, database, month).await?;
        meta_put(client, database, &done, "1").await?;
        // Renew the claim, so a long run keeps it.
        claim.renew(client, database).await?;
        tracing::info!(month, "usage_daily reconciled with the raw ledger");
    }
    meta_put(client, database, ROLLUP_RECONCILED, "1").await?;
    Ok(true)
}

/// Add to `usage_daily` what the raw ledger counts for `month` (YYYYMM)
/// beyond what the rollup already holds. Counts are topped up column by
/// column; the float sums move only with the request count, so rounding
/// differences between two sums of the same rows add nothing. The insert
/// carries a token per month, so a replica that computed the same difference
/// at the same time (its claim lapsed) has its copy discarded. A row written
/// in the instant between the two reads can still be counted twice.
async fn reconcile_month(
    client: &Client,
    database: &str,
    month: u32,
) -> Result<(), TelemetryError> {
    let columns = ROLLUP_COUNTS
        .iter()
        .chain(ROLLUP_FLOATS.iter())
        .copied()
        .collect::<Vec<_>>();
    let added = ROLLUP_COUNTS
        .iter()
        .map(|c| format!("greatest(raw.{c}, rolled.{c}) - rolled.{c}"))
        .chain(
            ROLLUP_FLOATS
                .iter()
                .map(|c| format!("if(raw.requests > rolled.requests, raw.{c} - rolled.{c}, 0)")),
        )
        .collect::<Vec<_>>();
    let missing = ROLLUP_COUNTS
        .iter()
        .map(|c| format!("raw.{c} > rolled.{c}"))
        .collect::<Vec<_>>();
    let rolled_sums = columns
        .iter()
        .map(|c| format!("sum({c}) AS {c}"))
        .collect::<Vec<_>>();
    let sql = format!(
        "INSERT INTO {database}.usage_daily (day, tenant_id, key_id, model, {columns})
         SELECT day, tenant_id, key_id, model, {added}
         FROM (
             SELECT {select} FROM {database}.usage
             WHERE request_type != '{bench}' AND toYYYYMM(ts) = {month}
             GROUP BY day, tenant_id, key_id, model
         ) AS raw
         LEFT JOIN (
             SELECT day, tenant_id, key_id, model, {rolled_sums}
             FROM {database}.usage_daily
             WHERE toYYYYMM(day) = {month}
             GROUP BY day, tenant_id, key_id, model
         ) AS rolled USING (day, tenant_id, key_id, model)
         WHERE {missing}",
        columns = columns.join(", "),
        added = added.join(", "),
        select = rollup_select(),
        bench = obleth_config::BENCHMARK_REQUEST_TYPE,
        rolled_sums = rolled_sums.join(", "),
        missing = missing.join(" OR "),
    );
    client
        .query(&sql)
        .with_option(
            "insert_deduplication_token",
            format!("{ROLLUP_RECONCILED}-{month}"),
        )
        .execute()
        .await?;
    Ok(())
}

/// True when `usage_daily_mv` exists with exactly `select` as its query.
/// ClickHouse stores views re-formatted (`create_table_query` gains a column
/// list and parenthesised predicates), so the intended SELECT is formatted by
/// the server itself and compared with the stored `as_select`.
async fn view_matches(
    client: &Client,
    database: &str,
    select: &str,
) -> Result<bool, TelemetryError> {
    let matches = client
        .query(
            "SELECT formatQuerySingleLine(?) = as_select FROM system.tables
             WHERE database = ? AND name = 'usage_daily_mv'",
        )
        .bind(select)
        .bind(database)
        .fetch_optional::<u8>()
        .await?;
    Ok(matches == Some(1))
}

/// Tables that let an account system watch where its keys are used from.
///
/// - `key_rejections`: refused uses of real keys (disabled, outside the
///   key's allowed networks, its tenant suspended or outside its access
///   hours, or a model its tenant's list leaves out), one row per key,
///   address and reason per
///   [`REJECTION_WINDOW`], with a count.
/// - `key_country_seen`: the first and last time each key was seen from each
///   country, kept forever (the raw ledger is pruned, this is not), fed by a
///   materialized view on `usage`. Rows written before countries were
///   recorded have none, so it starts empty.
/// - `key_network_seen`: the same per client network, kept as long as client
///   addresses are (a row goes once the key has not been seen from the
///   network for that long). Seeded once from the ledger, then fed by a
///   materialized view, so `key-sources` reads it instead of scanning the
///   whole retention of the ledger on every call.
///
/// Then, when the client address retention changed since the column TTLs
/// were last set, moves every client-identifying column to the new TTL once.
async fn ensure_key_watch(
    client: &Client,
    database: &str,
    ip_days: u32,
) -> Result<(), TelemetryError> {
    let ip_ttl = client_ip_ttl(ip_days);
    client
        .query(&format!(
            "CREATE TABLE IF NOT EXISTS {database}.key_rejections (
                ts_ms Int64,
                key_id UUID,
                key_name String DEFAULT '',
                tenant_id UUID,
                tenant_name String DEFAULT '',
                reason LowCardinality(String),
                client_ip String DEFAULT '' {ip_ttl},
                client_country LowCardinality(String) DEFAULT '',
                user_agent String DEFAULT '' {ip_ttl},
                path String DEFAULT '',
                count UInt64 DEFAULT 1,
                ts DateTime64(3) MATERIALIZED fromUnixTimestamp64Milli(ts_ms)
            ) ENGINE = MergeTree()
            PARTITION BY toYYYYMM(ts)
            ORDER BY (key_id, ts_ms)
            {}
            SETTINGS ttl_only_drop_parts = 1",
            key_rejections_ttl()
        ))
        .execute()
        .await?;
    // Tables created before the TTL get it once. Setting a TTL rewrites the
    // table's parts in the background (a mutation); the table is small.
    if meta_count(client, database, KEY_REJECTIONS_TTL_MARKER).await? == 0 {
        client
            .query(&format!(
                "ALTER TABLE {database}.key_rejections MODIFY SETTING ttl_only_drop_parts = 1"
            ))
            .execute()
            .await?;
        client
            .query(&format!(
                "ALTER TABLE {database}.key_rejections MODIFY {}",
                key_rejections_ttl()
            ))
            .execute()
            .await?;
        meta_put(client, database, KEY_REJECTIONS_TTL_MARKER, "1").await?;
    }
    client
        .query(&format!(
            "CREATE TABLE IF NOT EXISTS {database}.key_country_seen (
                key_id UUID,
                client_country LowCardinality(String),
                first_seen_ms SimpleAggregateFunction(min, Int64),
                last_seen_ms SimpleAggregateFunction(max, Int64)
            ) ENGINE = AggregatingMergeTree()
            ORDER BY (key_id, client_country)"
        ))
        .execute()
        .await?;
    client
        .query(&format!(
            "CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.key_country_seen_mv
            TO {database}.key_country_seen AS
            SELECT key_id, client_country,
                   min(ts_ms) AS first_seen_ms, max(ts_ms) AS last_seen_ms
            FROM {database}.usage
            WHERE client_country != ''
            GROUP BY key_id, client_country"
        ))
        .execute()
        .await?;
    client
        .query(&format!(
            "CREATE TABLE IF NOT EXISTS {database}.key_network_seen (
                key_id UUID,
                client_network String,
                first_seen_ms SimpleAggregateFunction(min, Int64),
                last_seen_ms SimpleAggregateFunction(max, Int64)
            ) ENGINE = AggregatingMergeTree()
            ORDER BY (key_id, client_network)
            {}",
            key_network_ttl(ip_days)
        ))
        .execute()
        .await?;
    client
        .query(&format!(
            "CREATE MATERIALIZED VIEW IF NOT EXISTS {database}.key_network_seen_mv
            TO {database}.key_network_seen AS
            SELECT key_id, client_network,
                   min(ts_ms) AS first_seen_ms, max(ts_ms) AS last_seen_ms
            FROM {database}.usage
            WHERE client_network != ''
            GROUP BY key_id, client_network"
        ))
        .execute()
        .await?;
    // Seed from the addresses the ledger still holds, after the view exists
    // so nothing written meanwhile is missed. Rows the view also caught are
    // counted twice, which `min` and `max` absorb, so replicas racing here
    // (or a seed cut short and re-run at the next start) do no harm.
    if meta_count(client, database, KEY_NETWORK_SEEN_MARKER).await? == 0 {
        client
            .query(&format!(
                "INSERT INTO {database}.key_network_seen
                 SELECT key_id, client_network, min(ts_ms), max(ts_ms)
                 FROM {database}.usage
                 WHERE client_network != ''
                 GROUP BY key_id, client_network"
            ))
            .with_option("insert_deduplicate", "0")
            .execute()
            .await?;
        meta_put(client, database, KEY_NETWORK_SEEN_MARKER, "1").await?;
    }

    // The TTL a column was created with is the retention in force when it
    // was added, recorded here the first time. A later change is applied with
    // one ALTER per table; ClickHouse then re-evaluates the TTL on existing
    // parts in the background (one mutation per table).
    let applied = meta_latest(client, database, CLIENT_IP_TTL_META).await?;
    let wanted = ip_days.to_string();
    match applied {
        Some(days) if days == wanted => {}
        None => meta_put(client, database, CLIENT_IP_TTL_META, &wanted).await?,
        Some(previous) => {
            for statement in client_address_ttl_alters(database, &ip_ttl) {
                client.query(&statement).execute().await?;
            }
            client
                .query(&format!(
                    "ALTER TABLE {database}.key_network_seen MODIFY {}",
                    key_network_ttl(ip_days)
                ))
                .execute()
                .await?;
            meta_put(client, database, CLIENT_IP_TTL_META, &wanted).await?;
            tracing::info!(
                from_days = %previous,
                to_days = ip_days,
                "client address retention changed; column TTLs updated \
                 (ClickHouse re-applies them to stored rows in the background)"
            );
        }
    }
    Ok(())
}

/// The client-identifying columns of each table that keeps them.
const CLIENT_ADDRESS_COLUMNS: &[(&str, &[&str])] = &[
    ("usage", &["client_ip", "client_network", "user_agent"]),
    ("key_rejections", &["client_ip", "user_agent"]),
];

/// One `ALTER` per table moving all its client-identifying columns to
/// `ip_ttl`, so a retention change queues one mutation per table.
fn client_address_ttl_alters(database: &str, ip_ttl: &str) -> Vec<String> {
    CLIENT_ADDRESS_COLUMNS
        .iter()
        .map(|(table, columns)| {
            let clauses = columns
                .iter()
                .map(|c| format!("MODIFY COLUMN {c} String DEFAULT '' {ip_ttl}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("ALTER TABLE {database}.{table} {clauses}")
        })
        .collect()
}

/// The table TTL of `key_rejections`.
fn key_rejections_ttl() -> String {
    format!("TTL toDate(fromUnixTimestamp64Milli(ts_ms)) + INTERVAL {KEY_REJECTIONS_TTL_DAYS} DAY")
}

/// The most recently written value under `key` in `usage_meta`, if any.
async fn meta_latest(
    client: &Client,
    database: &str,
    key: &str,
) -> Result<Option<String>, TelemetryError> {
    let rows = client
        .query(&format!(
            "SELECT value FROM {database}.usage_meta WHERE key = ? \
             ORDER BY updated_at DESC LIMIT 1"
        ))
        .bind(key)
        .fetch_all::<String>()
        .await?;
    Ok(rows.into_iter().next())
}

async fn meta_count(client: &Client, database: &str, key: &str) -> Result<u64, TelemetryError> {
    Ok(client
        .query(&format!(
            "SELECT count() FROM {database}.usage_meta WHERE key = ?"
        ))
        .bind(key)
        .fetch_one::<u64>()
        .await?)
}

async fn meta_put(
    client: &Client,
    database: &str,
    key: &str,
    value: &str,
) -> Result<(), TelemetryError> {
    client
        .query(&format!(
            "INSERT INTO {database}.usage_meta (key, value) VALUES (?, ?)"
        ))
        .bind(key)
        .bind(value)
        .execute()
        .await?;
    Ok(())
}

/// One process's claim to a job that a single replica does.
///
/// ClickHouse has no compare-and-set, so replicas elect one: a replica that
/// sees no live claim records its own, stamped with the server's clock, waits
/// for concurrent claims to land, and only the earliest live claim proceeds.
/// A claim made after another was already visible is later, so it loses even
/// if the first claimant has long since decided it won. A claim not renewed
/// within [`CLAIM_LEASE`] belongs to a replica that stopped, and is ignored.
///
/// A replica that only waits leaves nothing behind: it looks before it
/// claims, and withdraws a claim that lost. Otherwise its claim would be the
/// earliest when the next replica looks, and none would ever win.
struct Claim {
    /// The `usage_meta` key the claims are recorded under.
    key: &'static str,
    /// The claim this process last won with. It keeps the job through a
    /// failed attempt while that claim is live.
    held: Option<String>,
}

impl Claim {
    fn new(key: &'static str) -> Self {
        Self { key, held: None }
    }

    fn withdrawn_key(&self) -> String {
        format!("{}_withdrawn", self.key)
    }

    /// The earliest live claim of any replica, if there is one.
    async fn earliest(
        &self,
        client: &Client,
        database: &str,
    ) -> Result<Option<String>, TelemetryError> {
        let earliest = client
            .query(&format!(
                "SELECT min(value) FROM (
                     SELECT value FROM {database}.usage_meta
                     WHERE key = ? AND value NOT IN (
                         SELECT value FROM {database}.usage_meta WHERE key = ?
                     )
                     GROUP BY value HAVING max(updated_at) > now64(3) - toIntervalSecond(?)
                 )"
            ))
            .bind(self.key)
            .bind(self.withdrawn_key())
            .bind(CLAIM_LEASE.as_secs())
            .fetch_one::<String>()
            .await?;
        Ok((!earliest.is_empty()).then_some(earliest))
    }

    /// True when this process has the job.
    async fn win(&mut self, client: &Client, database: &str) -> Result<bool, TelemetryError> {
        if let Some(live) = self.earliest(client, database).await? {
            if self.held.as_ref() != Some(&live) {
                return Ok(false);
            }
            self.renew(client, database).await?;
            return Ok(true);
        }
        self.held = None;
        let now_ms = client
            .query("SELECT toUnixTimestamp64Milli(now64(3))")
            .fetch_one::<i64>()
            .await?;
        let claim = format!("{now_ms:020}-{}", Uuid::new_v4());
        meta_put(client, database, self.key, &claim).await?;
        tokio::time::sleep(CLAIM_SETTLE).await;
        if self.earliest(client, database).await?.as_ref() == Some(&claim) {
            self.held = Some(claim);
            return Ok(true);
        }
        meta_put(client, database, &self.withdrawn_key(), &claim).await?;
        Ok(false)
    }

    /// Keep a won claim live, so a long run keeps the job.
    async fn renew(&self, client: &Client, database: &str) -> Result<(), TelemetryError> {
        match &self.held {
            Some(claim) => meta_put(client, database, self.key, claim).await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod conv_tests {
    use super::*;

    #[test]
    fn each_stream_and_outcome_is_counted_apart() {
        let stats = TelemetryStats::default();
        stats.lose(Stream::Usage, Outcome::Dropped, 1);
        stats.lose(Stream::Usage, Outcome::Spilled, 4);
        stats.lose(Stream::Spans, Outcome::Dropped, 2);
        stats.lose(Stream::Rejections, Outcome::Dropped, 3);
        let totals: Vec<(Stream, Outcome, u64)> = stats.losses().collect();
        assert_eq!(
            totals,
            vec![
                (Stream::Usage, Outcome::Dropped, 1),
                (Stream::Usage, Outcome::Spilled, 4),
                (Stream::Spans, Outcome::Dropped, 2),
                (Stream::Rejections, Outcome::Dropped, 3),
            ]
        );
    }

    fn record() -> UsageRecord {
        UsageRecord {
            request_id: uuid::Uuid::new_v4(),
            tenant_id: uuid::Uuid::nil(),
            key_id: uuid::Uuid::nil(),
            model: "m".into(),
            admission: "ok".into(),
            weight: 1,
            input_tokens: 1,
            output_tokens: 1,
            cached_input_tokens: 0,
            estimated_tokens: 2,
            queue_wait_ms: 0,
            wait_estimate_ms: 0,
            ttft_ms: 0,
            total_ms: 1,
            status_code: 200,
            cache_status: "off".into(),
            cost_usd: 0.0,
            energy_wh: 0.0,
            energy_cost_usd: 0.0,
            co2_g: 0.0,
            ts_ms: 0,
            session_id: String::new(),
            session_id_source: String::new(),
            request_type: "chat".into(),
            device_id: String::new(),
            end_user: String::new(),
            parent_request_id: Uuid::nil(),
            model_variant: String::new(),
            reasoning_effort: String::new(),
            reasoning_effort_requested: String::new(),
            model_family: String::new(),
            key_name: String::new(),
            tenant_name: String::new(),
            streamed: false,
            error_class: String::new(),
            error_reason: String::new(),
            client_ip: String::new(),
            client_network: String::new(),
            client_country: String::new(),
            user_agent: String::new(),
        }
    }

    #[tokio::test]
    async fn starts_without_clickhouse_and_spills_to_the_wal() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        // Port 1 on loopback refuses connections.
        let sink = TelemetrySink::start(
            "http://127.0.0.1:1",
            "obleth",
            "default",
            "",
            wal_path.to_str().unwrap(),
            Duration::from_millis(100),
        )
        .await
        .expect("sink must start while ClickHouse is unreachable");
        sink.record(record());
        let stats = sink.stats();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while stats.lost(Stream::Usage, Outcome::Spilled) == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 1);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    #[tokio::test]
    async fn shutdown_spills_queued_records_when_clickhouse_is_down() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let sink = TelemetrySink::start(
            "http://127.0.0.1:1",
            "obleth",
            "default",
            "",
            wal_path.to_str().unwrap(),
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        for _ in 0..25 {
            sink.record(record());
        }
        sink.shutdown().await;
        // Settled by the time shutdown returns, with no waiting on ticks.
        let stats = sink.stats();
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 25);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        // Recording after shutdown neither panics nor blocks.
        sink.record(record());
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// Rows are batched for the flush interval even though WAL replay ticks
    /// every second; a one-row insert per tick is what floods ClickHouse with
    /// parts to merge.
    #[tokio::test]
    async fn rows_wait_for_the_flush_interval() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let sink = TelemetrySink::start(
            "http://127.0.0.1:1",
            "obleth",
            "default",
            "",
            wal_path.to_str().unwrap(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        for _ in 0..3 {
            sink.record(record());
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let stats = sink.stats();
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 0);
        sink.shutdown().await;
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 3);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    #[tokio::test]
    async fn an_unreachable_ledger_spills_to_the_wal() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let sink = TelemetrySink::start(
            "http://127.0.0.1:1",
            "obleth",
            "default",
            "",
            wal_path.to_str().unwrap(),
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        for _ in 0..7 {
            sink.record(record());
        }
        sink.shutdown().await;
        let stats = sink.stats();
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 7);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    #[tokio::test]
    async fn invalid_database_name_still_fails_start() {
        let result = TelemetrySink::start(
            "http://127.0.0.1:1",
            "bad-name;",
            "default",
            "",
            "unused",
            Duration::from_millis(100),
        )
        .await;
        assert!(matches!(result, Err(TelemetryError::InvalidDatabase(_))));
    }

    #[tokio::test]
    async fn schema_ready_reports_spill_mode_at_boot_when_unreachable() {
        let sink = TelemetrySink::start(
            "http://127.0.0.1:1",
            "obleth",
            "default",
            "",
            "unused",
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert!(!sink.schema_ready());
    }

    /// A schema setup that keeps failing must count every attempt (drives the
    /// error-level escalation at `SCHEMA_FAILURE_ALERT_THRESHOLD`) rather than
    /// silently retrying at `debug` forever.
    #[tokio::test]
    async fn schema_setup_failures_are_counted() {
        let ready = Arc::new(AtomicBool::new(false));
        let client = Client::default().with_url("http://127.0.0.1:1");
        let mut setup = SchemaSetup::new(client, "obleth", &ready, "unused-test-wal");
        for expected in 1..=3u64 {
            assert!(!setup.attempt().await);
            assert_eq!(setup.failures, expected);
        }
        assert!(!ready.load(Ordering::Acquire));
    }

    /// Start returns at once even when ClickHouse accepts connections but
    /// never answers, and rows spill meanwhile.
    #[tokio::test]
    async fn start_does_not_wait_for_schema_setup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Accept and hold every connection without a reply.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let sink = tokio::time::timeout(
            Duration::from_millis(500),
            TelemetrySink::start(
                &url,
                "obleth",
                "default",
                "",
                wal_path.to_str().unwrap(),
                Duration::from_millis(100),
            ),
        )
        .await
        .expect("start must not wait for ClickHouse")
        .unwrap();
        assert!(!sink.schema_ready());
        for _ in 0..5 {
            sink.record(record());
        }
        sink.shutdown().await;
        let stats = sink.stats();
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 5);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// A flusher whose ClickHouse refuses connections and has no schema.
    fn offline_flusher(wal_path: &str) -> Flusher {
        Flusher {
            client: Client::default().with_url("http://127.0.0.1:1"),
            schema_ready: Arc::new(AtomicBool::new(false)),
            wal: wal::Wal::new(wal_path),
            flush_interval: Duration::from_millis(100),
            backoff: Backoff::default(),
            replay_backoff: Backoff::default(),
            stats: Arc::default(),
        }
    }

    /// The ids and deduplication token of each batch the WAL replays.
    async fn replayed_batches(wal: &wal::Wal) -> Vec<(Vec<Uuid>, String)> {
        let mut replayed = Vec::new();
        while let Some(batch) = wal.next_batch().await.unwrap() {
            let ids = batch.records.iter().map(|r| r.request_id).collect();
            replayed.push((ids, dedup_token(&batch.records)));
            wal.commit(&batch).await.unwrap();
        }
        replayed
    }

    /// A full batch of rows carrying the longest client-supplied fields, in
    /// four-byte characters, is more than one spill batch of bytes. It is
    /// split before the insert is tried, so every row spills, and each batch
    /// replays with the rows and deduplication token its insert had.
    #[tokio::test]
    async fn wide_rows_spill_in_batches_that_replay_unchanged() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let mut flusher = offline_flusher(directory.join("usage.jsonl").to_str().unwrap());
        let wide = "\u{1F600}";
        let rows: Vec<UsageRecord> = (0..BATCH_MAX)
            .map(|_| {
                let mut rec = record();
                rec.session_id = wide.repeat(200);
                rec.end_user = wide.repeat(128);
                rec.user_agent = wide.repeat(256);
                rec.error_reason = wide.repeat(300);
                rec
            })
            .collect();
        let expected: Vec<(Vec<Uuid>, String)> = wal::batches(&rows)
            .into_iter()
            .map(|b| (b.iter().map(|r| r.request_id).collect(), dedup_token(b)))
            .collect();
        assert!(expected.len() > 1, "the rows need more than one batch");

        let mut buf = rows;
        flusher.flush(&mut buf).await;
        assert!(buf.is_empty());
        let stats = &flusher.stats;
        assert_eq!(
            stats.lost(Stream::Usage, Outcome::Spilled),
            BATCH_MAX as u64
        );
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        assert_eq!(replayed_batches(&flusher.wal).await, expected);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// The stats say how long the oldest spill has waited, and nothing once
    /// it has replayed.
    #[tokio::test]
    async fn the_oldest_spill_is_noted_until_it_replays() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let mut flusher = offline_flusher(directory.join("usage.jsonl").to_str().unwrap());
        flusher.side_work().await;
        assert_eq!(flusher.stats.oldest_spill_ms.load(Ordering::Relaxed), 0);
        flusher.flush(&mut vec![record()]).await;
        flusher.side_work().await;
        assert!(flusher.stats.oldest_spill_ms.load(Ordering::Relaxed) > 0);
        assert!(flusher.stats.oldest_spill_age() < Duration::from_secs(60));
        replayed_batches(&flusher.wal).await;
        flusher.side_work().await;
        assert_eq!(flusher.stats.oldest_spill_age(), Duration::ZERO);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// Only a record too large to spill even alone is dropped; the records
    /// around it spill.
    #[tokio::test]
    async fn an_unspillable_record_is_dropped_alone() {
        let directory =
            std::env::temp_dir().join(format!("obleth-sink-test-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let mut flusher = offline_flusher(directory.join("usage.jsonl").to_str().unwrap());
        let mut huge = record();
        huge.error_reason = "x".repeat(2 * 1024 * 1024);
        let (before, after) = (record(), record());
        let mut buf = vec![before.clone(), huge, after.clone()];
        flusher.flush(&mut buf).await;
        let stats = &flusher.stats;
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 2);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 1);
        let replayed: Vec<Uuid> = replayed_batches(&flusher.wal)
            .await
            .into_iter()
            .flat_map(|(ids, _)| ids)
            .collect();
        assert_eq!(replayed, [before.request_id, after.request_id]);
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    #[test]
    fn replay_backoff_grows_to_one_minute_and_resets() {
        let mut backoff = Backoff::default();
        assert!(backoff.ready());
        for _ in 0..10 {
            backoff.fail();
        }
        assert!(!backoff.ready());
        assert_eq!(backoff.delay, Duration::from_secs(60));
        backoff.reset();
        assert!(backoff.ready());
        assert_eq!(backoff.delay, Duration::from_secs(1));
    }
    #[test]
    fn usage_row_mirrors_session_source() {
        let rec = UsageRecord {
            request_id: uuid::Uuid::nil(),
            tenant_id: uuid::Uuid::nil(),
            key_id: uuid::Uuid::nil(),
            model: "m".into(),
            admission: "ok".into(),
            weight: 1,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            estimated_tokens: 0,
            queue_wait_ms: 0,
            wait_estimate_ms: 0,
            ttft_ms: 0,
            total_ms: 0,
            status_code: 200,
            cache_status: "off".into(),
            cost_usd: 0.0,
            energy_wh: 0.0,
            energy_cost_usd: 0.0,
            co2_g: 0.0,
            ts_ms: 0,
            session_id: "abc".into(),
            session_id_source: "derived".into(),
            request_type: "chat".into(),
            device_id: "dev-1".into(),
            end_user: String::new(),
            parent_request_id: Uuid::nil(),
            model_variant: String::new(),
            reasoning_effort: String::new(),
            reasoning_effort_requested: String::new(),
            model_family: String::new(),
            key_name: String::new(),
            tenant_name: String::new(),
            streamed: false,
            error_class: String::new(),
            error_reason: String::new(),
            client_ip: String::new(),
            client_network: String::new(),
            client_country: String::new(),
            user_agent: String::new(),
        };
        let row = UsageRow::from(&rec);
        assert_eq!(row.session_id_source, "derived");
        assert_eq!(row.device_id, "dev-1");
    }

    #[test]
    fn usage_row_mirrors_energy_fields() {
        let mut rec = UsageRecord {
            request_id: uuid::Uuid::nil(),
            tenant_id: uuid::Uuid::nil(),
            key_id: uuid::Uuid::nil(),
            model: "m".into(),
            admission: "ok".into(),
            weight: 1,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            estimated_tokens: 0,
            queue_wait_ms: 0,
            wait_estimate_ms: 0,
            ttft_ms: 0,
            total_ms: 0,
            status_code: 200,
            cache_status: "off".into(),
            cost_usd: 0.0,
            energy_wh: 0.0,
            energy_cost_usd: 0.0,
            co2_g: 0.0,
            ts_ms: 0,
            session_id: "abc".into(),
            session_id_source: "derived".into(),
            request_type: "chat".into(),
            device_id: "dev-1".into(),
            end_user: String::new(),
            parent_request_id: Uuid::nil(),
            model_variant: String::new(),
            reasoning_effort: String::new(),
            reasoning_effort_requested: String::new(),
            model_family: String::new(),
            key_name: String::new(),
            tenant_name: String::new(),
            streamed: false,
            error_class: String::new(),
            error_reason: String::new(),
            client_ip: String::new(),
            client_network: String::new(),
            client_country: String::new(),
            user_agent: String::new(),
        };
        rec.energy_wh = 1.5;
        rec.energy_cost_usd = 0.0002;
        rec.co2_g = 0.6;
        let row = UsageRow::from(&rec);
        assert_eq!(row.energy_wh, 1.5);
        assert_eq!(row.energy_cost_usd, 0.0002);
        assert_eq!(row.co2_g, 0.6);
    }

    #[test]
    fn usage_row_mirrors_cached_input_tokens() {
        let mut rec = record();
        rec.input_tokens = 120;
        rec.cached_input_tokens = 96;
        let row = UsageRow::from(&rec);
        assert_eq!(row.input_tokens, 120);
        assert_eq!(row.cached_input_tokens, 96);
    }

    #[test]
    fn usage_row_mirrors_the_parent_request_and_variant() {
        let mut rec = record();
        let row = UsageRow::from(&rec);
        assert!(row.parent_request_id.is_nil());
        assert_eq!(row.model_variant, "");

        let parent = Uuid::new_v4();
        rec.parent_request_id = parent;
        rec.model_variant = "glm-5-3-spec".into();
        let row = UsageRow::from(&rec);
        assert_eq!(row.parent_request_id, parent);
        assert_eq!(row.model_variant, "glm-5-3-spec");
        rec.reasoning_effort = "low".into();
        rec.reasoning_effort_requested = "none".into();
        rec.model_family = "acme".into();
        let row = UsageRow::from(&rec);
        assert_eq!(
            (
                row.reasoning_effort,
                row.reasoning_effort_requested,
                row.model_family
            ),
            ("low", "none", "acme")
        );
    }

    #[test]
    fn usage_row_carries_the_key_and_tenant_names() {
        let mut rec = record();
        rec.key_name = "alice-notebook-1700000000000".into();
        rec.tenant_name = "research".into();
        let row = UsageRow::from(&rec);
        assert_eq!(
            (row.key_name, row.tenant_name),
            ("alice-notebook-1700000000000", "research")
        );
    }

    #[test]
    fn usage_row_carries_the_client() {
        let mut rec = record();
        rec.client_ip = "203.0.113.9".into();
        rec.client_network = "203.0.113.0/24".into();
        rec.client_country = "DE".into();
        rec.user_agent = "curl/8.0".into();
        let row = UsageRow::from(&rec);
        assert_eq!(
            (
                row.client_ip,
                row.client_network,
                row.client_country,
                row.user_agent
            ),
            ("203.0.113.9", "203.0.113.0/24", "DE", "curl/8.0")
        );
        // A WAL record written before the columns existed replays as unknown.
        let mut old = serde_json::to_value(record()).unwrap();
        for field in [
            "client_ip",
            "client_network",
            "client_country",
            "user_agent",
        ] {
            old.as_object_mut().unwrap().remove(field);
        }
        let old: UsageRecord = serde_json::from_value(old).unwrap();
        assert_eq!(old.client_ip, "");
        assert_eq!(old.client_country, "");
    }

    fn rejection(key: u128, ip: &str, reason: KeyRejectionReason, ts_ms: i64) -> KeyRejection {
        KeyRejection {
            ts_ms,
            key_id: Uuid::from_u128(key),
            key_name: "k".into(),
            tenant_id: Uuid::nil(),
            tenant_name: "t".into(),
            reason,
            client_ip: ip.into(),
            client_country: String::new(),
            user_agent: "ua".into(),
            path: "/v1/chat/completions".into(),
            count: 1,
        }
    }

    #[test]
    fn rejections_fold_to_one_row_per_key_address_and_reason() {
        let mut window = RejectionWindow::default();
        for i in 0..1000 {
            window.add(rejection(
                1,
                "203.0.113.9",
                KeyRejectionReason::Disabled,
                100 + i,
            ));
        }
        window.add(rejection(
            1,
            "203.0.113.9",
            KeyRejectionReason::IpNotAllowed,
            50,
        ));
        window.add(rejection(
            1,
            "198.51.100.1",
            KeyRejectionReason::Disabled,
            60,
        ));
        window.add(rejection(
            2,
            "203.0.113.9",
            KeyRejectionReason::Disabled,
            70,
        ));
        let (rows, overflow) = window.take();
        assert_eq!(overflow, 0);
        assert_eq!(rows.len(), 4);
        // Oldest first; a folded row keeps its first refusal's time.
        assert_eq!(
            rows.iter().map(|r| r.ts_ms).collect::<Vec<_>>(),
            [50, 60, 70, 100]
        );
        let hammered = rows.iter().find(|r| r.ts_ms == 100).unwrap();
        assert_eq!(hammered.count, 1000);
        assert!(rows.iter().filter(|r| r.ts_ms != 100).all(|r| r.count == 1));
        // The window starts over empty.
        assert_eq!(window.take().0.len(), 0);
    }

    #[test]
    fn a_full_rejection_window_counts_instead_of_growing() {
        let mut window = RejectionWindow::default();
        for i in 0..(REJECTION_WINDOW_MAX_ROWS as u32 + 5) {
            let ip = std::net::Ipv4Addr::from(i).to_string();
            window.add(rejection(1, &ip, KeyRejectionReason::IpNotAllowed, 1));
        }
        // An address already in the window still folds.
        window.add(rejection(1, "0.0.0.0", KeyRejectionReason::IpNotAllowed, 1));
        let (rows, overflow) = window.take();
        assert_eq!(rows.len(), REJECTION_WINDOW_MAX_ROWS);
        assert_eq!(overflow, 5);
        assert_eq!(
            rows.iter().map(|r| r.count).sum::<u64>(),
            REJECTION_WINDOW_MAX_ROWS as u64 + 1
        );
    }

    #[test]
    fn rejection_rows_name_the_reason() {
        let r = rejection(1, "203.0.113.9", KeyRejectionReason::IpNotAllowed, 1);
        assert_eq!(KeyRejectionRow::from(&r).reason, "ip_not_allowed");
        let r = rejection(1, "203.0.113.9", KeyRejectionReason::Disabled, 1);
        assert_eq!(KeyRejectionRow::from(&r).reason, "disabled");
    }

    #[test]
    fn client_address_retention_defaults_to_90_days_and_is_clamped() {
        assert_eq!(parse_retention_days(None), 90);
        assert_eq!(parse_retention_days(Some("30")), 30);
        assert_eq!(parse_retention_days(Some(" 7 ")), 7);
        assert_eq!(parse_retention_days(Some("0")), 1);
        assert_eq!(parse_retention_days(Some("999999")), 3650);
        assert_eq!(parse_retention_days(Some("soon")), 90);
        assert_eq!(
            client_ip_ttl(90),
            "TTL toDate(fromUnixTimestamp64Milli(ts_ms)) + INTERVAL 90 DAY"
        );
    }

    #[test]
    fn usage_row_says_whether_the_reply_streamed() {
        let mut rec = record();
        assert!(!UsageRow::from(&rec).streamed);
        rec.streamed = true;
        assert!(UsageRow::from(&rec).streamed);
        // A WAL record written before the field existed replays as buffered.
        let mut old = serde_json::to_value(&rec).expect("serializes");
        old.as_object_mut().expect("object").remove("streamed");
        let replayed: UsageRecord = serde_json::from_value(old).expect("replays");
        assert!(!replayed.streamed);
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::*;

    fn with_id(id: u128) -> UsageRecord {
        let mut rec: UsageRecord = serde_json::from_value(serde_json::json!({
            "request_id": uuid::Uuid::nil(), "tenant_id": uuid::Uuid::nil(),
            "key_id": uuid::Uuid::nil(), "model": "m", "admission": "ok", "weight": 1,
            "input_tokens": 1, "output_tokens": 1, "estimated_tokens": 2,
            "queue_wait_ms": 0, "ttft_ms": 0, "total_ms": 1, "status_code": 200,
            "cache_status": "off", "ts_ms": 0
        }))
        .unwrap();
        rec.request_id = uuid::Uuid::from_u128(id);
        rec
    }

    #[test]
    fn dedup_token_is_stable_and_batch_specific() {
        let batch = [with_id(1), with_id(2)];
        assert_eq!(dedup_token(&batch), dedup_token(&batch.clone()));
        // Pinned: a replay after an upgrade must produce the same token.
        assert_eq!(dedup_token(&batch), "usage-2-bdaaca7fe0b2bbcc");
        assert_ne!(dedup_token(&batch), dedup_token(&[with_id(2), with_id(1)]));
        assert_ne!(dedup_token(&batch), dedup_token(&batch[..1]));
    }

    #[test]
    fn usage_row_zeroes_non_finite_figures() {
        let mut rec = with_id(1);
        rec.cost_usd = f64::NAN;
        rec.energy_wh = f64::INFINITY;
        rec.energy_cost_usd = f64::NEG_INFINITY;
        rec.co2_g = 2.5;
        let row = UsageRow::from(&rec);
        assert_eq!(row.cost_usd, 0.0);
        assert_eq!(row.energy_wh, 0.0);
        assert_eq!(row.energy_cost_usd, 0.0);
        assert_eq!(row.co2_g, 2.5);
    }
}

/// Run against a real ClickHouse by setting `OBLETH_TEST_CLICKHOUSE_URL`
/// (e.g. `http://127.0.0.1:18123`); without it these skip (see
/// [`test_clickhouse_url`]). Each test works in its own uniquely named
/// database and drops only that database.
#[cfg(test)]
mod schema_tests {
    use super::*;

    fn normalized(sql: &str) -> String {
        sql.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("( ", "(")
            .replace(" )", ")")
    }

    /// The generated CREATE TABLE is the one written out by hand before the
    /// column list existed.
    #[test]
    fn the_usage_ddl_is_unchanged() {
        let ip_ttl = client_ip_ttl(90);
        let before = format!(
            "CREATE TABLE IF NOT EXISTS db.usage (
            request_id UUID, tenant_id UUID, key_id UUID, model String,
            admission LowCardinality(String), weight Int64, input_tokens UInt32,
            output_tokens UInt32, cached_input_tokens UInt32 DEFAULT 0,
            estimated_tokens UInt32, queue_wait_ms UInt32,
            wait_estimate_ms UInt32 DEFAULT 0, ttft_ms UInt32,
            total_ms UInt32, status_code UInt16,
            cache_status LowCardinality(String) DEFAULT 'off',
            cost_usd Float64 DEFAULT 0, energy_wh Float64 DEFAULT 0,
            energy_cost_usd Float64 DEFAULT 0, co2_g Float64 DEFAULT 0, ts_ms Int64,
            session_id String DEFAULT '',
            session_id_source LowCardinality(String) DEFAULT '',
            request_type LowCardinality(String) DEFAULT '', device_id String DEFAULT '',
            end_user String DEFAULT '',
            parent_request_id UUID DEFAULT toUUID('00000000-0000-0000-0000-000000000000'),
            model_variant String DEFAULT '',
            reasoning_effort LowCardinality(String) DEFAULT '',
            reasoning_effort_requested LowCardinality(String) DEFAULT '',
            model_family String DEFAULT '', key_name String DEFAULT '',
            tenant_name String DEFAULT '', streamed Bool DEFAULT false,
            error_class LowCardinality(String) DEFAULT '', error_reason String DEFAULT '',
            client_ip String DEFAULT '' {ip_ttl}, client_network String DEFAULT '' {ip_ttl},
            client_country LowCardinality(String) DEFAULT '',
            user_agent String DEFAULT '' {ip_ttl},
            ts DateTime64(3) MATERIALIZED fromUnixTimestamp64Milli(ts_ms),
            INDEX idx_ts_ms ts_ms TYPE minmax GRANULARITY 4
        ) ENGINE = MergeTree()
        PARTITION BY toYYYYMMDD(ts)
        ORDER BY (tenant_id, ts_ms)"
        );
        assert_eq!(normalized(&usage_ddl("db", &ip_ttl)), normalized(&before));
    }

    /// The column list and the version move together: a column change without
    /// a new version would never reach a database that recorded the old one.
    /// After changing either, raise [`USAGE_SCHEMA_VERSION`] and record the
    /// new digest here.
    #[test]
    fn a_column_change_raises_the_schema_version() {
        // FNV-1a: stable, and enough to notice an edit.
        let mut text = String::new();
        for (name, ty, later) in USAGE_COLUMNS {
            text.push_str(&format!("{name}|{ty}|{later}\n"));
        }
        text.push_str(USAGE_TS_INDEX);
        let digest = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!((USAGE_SCHEMA_VERSION, digest), (2, 8049009289959515487));
    }

    #[test]
    fn older_tables_are_altered_in_one_statement() {
        let alter = usage_alter("db", "TTL x");
        assert!(alter.starts_with("ALTER TABLE db.usage ADD INDEX IF NOT EXISTS idx_ts_ms"));
        assert_eq!(alter.matches("ADD COLUMN IF NOT EXISTS").count(), 26);
        assert!(alter.contains("ADD COLUMN IF NOT EXISTS user_agent String DEFAULT '' TTL x"));
        assert!(
            !alter.contains(" request_id "),
            "original columns are not re-added"
        );
    }
}

#[cfg(test)]
mod clickhouse_tests {
    use super::*;

    fn fixture() -> Option<(Client, String)> {
        let url = test_clickhouse_url()?;
        let database = format!("obleth_test_{}", Uuid::new_v4().simple());
        Some((Client::default().with_url(url), database))
    }

    async fn scalar(client: &Client, sql: &str) -> u64 {
        client.query(sql).fetch_one::<u64>().await.unwrap()
    }

    /// A second boot finds the schema marker and sends no `ALTER` for
    /// `usage` or `spans`; an older table missing columns gets them in one.
    #[tokio::test]
    async fn a_second_boot_sends_no_alters() {
        let Some((client, database)) = fixture() else {
            return;
        };
        let alters_since = |since: u64| {
            format!(
                "SELECT count() FROM system.query_log WHERE type = 'QueryStart' \
                 AND event_time_microseconds >= fromUnixTimestamp64Milli({since}) \
                 AND (query LIKE 'ALTER TABLE {database}.usage %' \
                      OR query LIKE 'ALTER TABLE {database}.spans %')"
            )
        };
        let now = "SELECT toUInt64(toUnixTimestamp64Milli(now64(3)))";
        let first = scalar(&client, now).await;
        ensure_schema(&client, &database).await.unwrap();
        client.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
        assert!(
            scalar(&client, &alters_since(first)).await > 0,
            "the first boot is seen"
        );
        let columns = scalar(
            &client,
            &format!("SELECT count() FROM system.columns WHERE database = '{database}' AND table = 'usage'"),
        )
        .await;
        assert_eq!(
            columns as usize,
            USAGE_COLUMNS.len() + 1,
            "every column plus ts"
        );

        let started = scalar(&client, now).await;
        ensure_schema(&client, &database).await.unwrap();
        client.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
        let alters = scalar(&client, &alters_since(started)).await;
        assert_eq!(alters, 0, "the second boot altered nothing");

        // A table from before the newer columns, with no marker: one ALTER
        // brings it up to date.
        client
            .query(&format!(
                "ALTER TABLE {database}.usage DROP COLUMN user_agent, DROP COLUMN device_id"
            ))
            .execute()
            .await
            .unwrap();
        client
            .query(&format!(
                "ALTER TABLE {database}.usage_meta DELETE WHERE key = 'usage_schema_v{USAGE_SCHEMA_VERSION}' \
                 SETTINGS mutations_sync = 2"
            ))
            .execute()
            .await
            .unwrap();
        ensure_schema(&client, &database).await.unwrap();
        let restored = scalar(
            &client,
            &format!(
                "SELECT count() FROM system.columns WHERE database = '{database}' \
                 AND table = 'usage' AND name IN ('user_agent', 'device_id')"
            ),
        )
        .await;
        assert_eq!(restored, 2);
        client
            .query(&format!("DROP DATABASE {database}"))
            .execute()
            .await
            .unwrap();
    }

    async fn view_mtime(client: &Client, database: &str) -> String {
        client
            .query(
                "SELECT toString(metadata_modification_time) FROM system.tables
                 WHERE database = ? AND name = 'usage_daily_mv'",
            )
            .bind(database)
            .fetch_one::<String>()
            .await
            .unwrap()
    }

    fn record(id: u128) -> UsageRecord {
        let mut rec: UsageRecord = serde_json::from_value(serde_json::json!({
            "request_id": Uuid::nil(), "tenant_id": Uuid::nil(), "key_id": Uuid::nil(),
            "model": "m", "admission": "ok", "weight": 1, "input_tokens": 1,
            "output_tokens": 1, "estimated_tokens": 2, "queue_wait_ms": 0, "ttft_ms": 0,
            "total_ms": 1, "status_code": 200, "cache_status": "off",
            "ts_ms": 1_750_000_000_000i64, "request_type": "chat"
        }))
        .unwrap();
        rec.request_id = Uuid::from_u128(id);
        rec
    }

    fn flusher(client: &Client, database: &str) -> Flusher {
        Flusher {
            client: client.clone().with_database(database),
            schema_ready: Arc::new(AtomicBool::new(true)),
            wal: wal::Wal::new("unused-test-wal"),
            flush_interval: Duration::from_millis(100),
            backoff: Backoff::default(),
            replay_backoff: Backoff::default(),
            stats: Arc::default(),
        }
    }

    async fn drop_database(client: &Client, database: &str) {
        client
            .query(&format!("DROP DATABASE IF EXISTS {database}"))
            .execute()
            .await
            .unwrap();
    }

    /// Client columns, their TTLs, the rejections ledger and the per-country
    /// first-seen table come up on a fresh database and on a second boot,
    /// and a changed retention moves the TTLs once.
    /// `key_network_seen` is fed by its view, seeded once from rows written
    /// before it existed, and drops pairs not seen for the retention.
    #[tokio::test]
    async fn key_network_seen_is_fed_seeded_and_expires() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let flusher = flusher(&client, &database);
        let day = 86_400_000;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let row = |key: u128, network: &str, ts_ms: i64| {
            let mut rec = record(1);
            rec.key_id = Uuid::from_u128(key);
            rec.ts_ms = ts_ms;
            rec.client_ip = "203.0.113.9".into();
            rec.client_network = network.into();
            rec
        };
        flusher
            .insert(&[
                row(7, "203.0.113.0/24", now - 3 * day),
                row(7, "203.0.113.0/24", now - day),
                row(8, "198.51.100.0/24", now - 200 * day),
            ])
            .await
            .unwrap();
        let first_seen = format!(
            "SELECT toUInt64(min(first_seen_ms)) FROM {database}.key_network_seen \
             WHERE key_id = toUUID('{}')",
            Uuid::from_u128(7)
        );
        assert_eq!(scalar(&client, &first_seen).await, (now - 3 * day) as u64);

        // Forget the table and the marker: the next start seeds it from the
        // ledger, and a second start leaves it alone.
        for sql in [
            format!("TRUNCATE TABLE {database}.key_network_seen"),
            format!("ALTER TABLE {database}.usage_meta DELETE WHERE key = '{KEY_NETWORK_SEEN_MARKER}' SETTINGS mutations_sync = 2"),
        ] {
            client.query(&sql).execute().await.unwrap();
        }
        ensure_key_watch(&client, &database, 90).await.unwrap();
        ensure_key_watch(&client, &database, 90).await.unwrap();
        assert_eq!(scalar(&client, &first_seen).await, (now - 3 * day) as u64);

        // The pair last seen 200 days ago is past a 90-day retention, so it
        // is gone once parts are merged (or was dropped as it was written).
        client
            .query(&format!("OPTIMIZE TABLE {database}.key_network_seen FINAL"))
            .execute()
            .await
            .unwrap();
        let pairs = format!("SELECT count() FROM {database}.key_network_seen");
        assert_eq!(scalar(&client, &pairs).await, 1);
        drop_database(&client, &database).await;
    }

    #[tokio::test]
    async fn client_columns_and_key_watch_tables_are_applied_idempotently() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        ensure_schema(&client, &database).await.unwrap();
        let flusher = flusher(&client, &database);
        let mut rec = record(1);
        // Recent, or the address TTL blanks it as it is written.
        rec.ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        rec.key_id = Uuid::from_u128(7);
        rec.client_ip = "203.0.113.9".into();
        rec.client_network = "203.0.113.0/24".into();
        rec.client_country = "DE".into();
        rec.user_agent = "curl/8.0".into();
        flusher.insert(&[rec]).await.unwrap();
        let ip: String = client
            .query(&format!("SELECT client_ip FROM {database}.usage"))
            .fetch_one()
            .await
            .unwrap();
        assert_eq!(ip, "203.0.113.9");
        let seen =
            format!("SELECT count() FROM {database}.key_country_seen WHERE client_country = 'DE'");
        assert_eq!(scalar(&client, &seen).await, 1);
        let create: String = client
            .query("SELECT create_table_query FROM system.tables WHERE database = ? AND name = 'usage'")
            .bind(&database)
            .fetch_one()
            .await
            .unwrap();
        // Older servers print `INTERVAL 90 DAY`, 24.x `toIntervalDay(90)`.
        assert!(
            create.contains("INTERVAL 90 DAY") || create.contains("toIntervalDay(90)"),
            "{create}"
        );

        let rejections = RejectionFlusher {
            client: client.clone().with_database(&database),
            schema_ready: Arc::new(AtomicBool::new(true)),
            window: std::sync::Mutex::new(RejectionWindow::default()),
            stats: Arc::default(),
        };
        // Recent, or the table TTL drops it.
        let mut r = KeyRejection {
            ts_ms: rec_now_ms(),
            key_id: Uuid::from_u128(7),
            key_name: "k".into(),
            tenant_id: Uuid::nil(),
            tenant_name: "t".into(),
            reason: KeyRejectionReason::IpNotAllowed,
            client_ip: "198.51.100.1".into(),
            client_country: "US".into(),
            user_agent: "ua".into(),
            path: "/v1/models".into(),
            count: 1,
        };
        rejections.add(r.clone());
        r.ts_ms += 5;
        rejections.add(r);
        rejections.flush().await;
        let rows = format!("SELECT count() FROM {database}.key_rejections");
        let total = format!("SELECT sum(count) FROM {database}.key_rejections");
        assert_eq!(scalar(&client, &rows).await, 1);
        assert_eq!(scalar(&client, &total).await, 2);

        // Refused uses expire whole parts after 35 days, and so do spans
        // after 14.
        let create_of = |table: &'static str| {
            let client = client.clone();
            let database = database.clone();
            async move {
                client
                    .query("SELECT create_table_query FROM system.tables WHERE database = ? AND name = ?")
                    .bind(&database)
                    .bind(table)
                    .fetch_one::<String>()
                    .await
                    .unwrap()
            }
        };
        let rejections_ddl = create_of("key_rejections").await;
        assert!(
            rejections_ddl.contains("INTERVAL 35 DAY")
                || rejections_ddl.contains("toIntervalDay(35)"),
            "{rejections_ddl}"
        );
        assert!(
            rejections_ddl.contains("ttl_only_drop_parts = 1"),
            "{rejections_ddl}"
        );
        let spans_ddl = create_of("spans").await;
        assert!(spans_ddl.contains("ttl_only_drop_parts = 1"), "{spans_ddl}");

        // A changed retention is applied to the columns once.
        meta_put(&client, &database, CLIENT_IP_TTL_META, "30")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        ensure_key_watch(&client, &database, 90).await.unwrap();
        assert_eq!(
            meta_latest(&client, &database, CLIENT_IP_TTL_META)
                .await
                .unwrap()
                .as_deref(),
            Some("90")
        );
        drop_database(&client, &database).await;
    }

    fn rec_now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    /// A key_rejections table made before its TTL gets it at the next start.
    #[tokio::test]
    async fn an_old_key_rejections_table_gets_its_ttl() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        for sql in [
            format!("ALTER TABLE {database}.key_rejections REMOVE TTL"),
            format!("ALTER TABLE {database}.usage_meta DELETE WHERE key = '{KEY_REJECTIONS_TTL_MARKER}' SETTINGS mutations_sync = 2"),
        ] {
            client.query(&sql).execute().await.unwrap();
        }
        ensure_key_watch(&client, &database, 90).await.unwrap();
        let ddl: String = client
            .query("SELECT create_table_query FROM system.tables WHERE database = ? AND name = 'key_rejections'")
            .bind(&database)
            .fetch_one()
            .await
            .unwrap();
        assert!(
            ddl.contains("INTERVAL 35 DAY") || ddl.contains("toIntervalDay(35)"),
            "{ddl}"
        );
        drop_database(&client, &database).await;
    }

    #[test]
    fn a_retention_change_is_one_alter_per_table() {
        let alters = client_address_ttl_alters("db", "TTL x");
        assert_eq!(
            alters,
            vec![
                "ALTER TABLE db.usage MODIFY COLUMN client_ip String DEFAULT '' TTL x, \
                 MODIFY COLUMN client_network String DEFAULT '' TTL x, \
                 MODIFY COLUMN user_agent String DEFAULT '' TTL x",
                "ALTER TABLE db.key_rejections MODIFY COLUMN client_ip String DEFAULT '' TTL x, \
                 MODIFY COLUMN user_agent String DEFAULT '' TTL x",
            ]
        );
    }

    #[tokio::test]
    async fn second_boot_leaves_rollup_view_untouched() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let first = view_mtime(&client, &database).await;
        // metadata_modification_time has one-second resolution.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ensure_schema(&client, &database).await.unwrap();
        assert_eq!(view_mtime(&client, &database).await, first);
        // A changed definition is still applied.
        client
            .query(&format!("DROP VIEW {database}.usage_daily_mv"))
            .execute()
            .await
            .unwrap();
        client
            .query(&format!(
                "CREATE MATERIALIZED VIEW {database}.usage_daily_mv TO {database}.usage_daily AS
                 SELECT toDate(ts) AS day, tenant_id, key_id, model, count() AS requests
                 FROM {database}.usage GROUP BY day, tenant_id, key_id, model"
            ))
            .execute()
            .await
            .unwrap();
        ensure_schema(&client, &database).await.unwrap();
        let select: String = client
            .query(
                "SELECT as_select FROM system.tables
                 WHERE database = ? AND name = 'usage_daily_mv'",
            )
            .bind(&database)
            .fetch_one()
            .await
            .unwrap();
        assert!(select.contains("success_requests"), "{select}");
        drop_database(&client, &database).await;
    }

    /// (day, tenant, key, model) groups whose rollup differs from what the
    /// raw ledger sums to.
    async fn mismatched_groups(client: &Client, database: &str) -> u64 {
        let sums = ROLLUP_COUNTS
            .iter()
            .chain(ROLLUP_FLOATS.iter())
            .map(|c| format!("sum({c}) AS {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let differs = ROLLUP_COUNTS
            .iter()
            .map(|c| format!("raw.{c} != rolled.{c}"))
            .chain(
                ROLLUP_FLOATS
                    .iter()
                    .map(|c| format!("abs(raw.{c} - rolled.{c}) > 1e-9")),
            )
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!(
            "SELECT count() FROM (
                 SELECT {select} FROM {database}.usage WHERE request_type != '{bench}'
                 GROUP BY day, tenant_id, key_id, model
             ) AS raw
             FULL OUTER JOIN (
                 SELECT day, tenant_id, key_id, model, {sums} FROM {database}.usage_daily
                 GROUP BY day, tenant_id, key_id, model
             ) AS rolled USING (day, tenant_id, key_id, model)
             WHERE {differs}",
            select = rollup_select(),
            bench = obleth_config::BENCHMARK_REQUEST_TYPE,
        );
        scalar(client, &sql).await
    }

    /// History the rollup lacks is filled in from the raw ledger month by
    /// month: after a run that stopped partway (one month done, another
    /// half inserted), new traffic, and two more starts, every daily sum
    /// matches the raw ledger.
    #[tokio::test]
    async fn the_rollup_is_reconciled_with_the_raw_ledger() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let flusher = flusher(&client, &database);
        // The 10th of January, February and March 2025.
        let months = [1_736_467_200_000i64, 1_739_145_600_000, 1_741_564_800_000];
        let row = |id: u128, ts_ms: i64| {
            let mut rec = record(id);
            rec.ts_ms = ts_ms;
            rec.key_id = Uuid::from_u128(id % 2);
            rec.input_tokens = id as u32;
            rec.cost_usd = 0.1 * id as f64;
            if id.is_multiple_of(5) {
                rec.status_code = 502;
                rec.error_class = "upstream_error".into();
            }
            rec
        };
        // History written before the view existed.
        client
            .query(&format!("DROP VIEW {database}.usage_daily_mv"))
            .execute()
            .await
            .unwrap();
        let history: Vec<_> = (1..=30u128)
            .map(|id| row(id, months[id as usize % 3] + id as i64 * 3_600_000))
            .collect();
        flusher.insert(&history).await.unwrap();
        ensure_schema(&client, &database).await.unwrap();

        // A run that stopped partway: January done, and February's insert
        // cut short after one key's rows.
        reconcile_month(&client, &database, 202501).await.unwrap();
        meta_put(
            &client,
            &database,
            &format!("{ROLLUP_RECONCILED}_202501"),
            "1",
        )
        .await
        .unwrap();
        client
            .query(&format!(
                "INSERT INTO {database}.usage_daily
                 SELECT {} FROM {database}.usage
                 WHERE toYYYYMM(ts) = 202502 AND key_id = toUUID('{}')
                 GROUP BY day, tenant_id, key_id, model",
                rollup_select(),
                Uuid::from_u128(1)
            ))
            .execute()
            .await
            .unwrap();
        assert!(mismatched_groups(&client, &database).await > 0);

        // New traffic reaches the rollup through the view.
        flusher
            .insert(&[row(101, months[1]), row(102, rec_now_ms())])
            .await
            .unwrap();
        // Two starts.
        assert!(
            reconcile_rollup(&client, &database, &mut Claim::new(ROLLUP_RECONCILE_CLAIM))
                .await
                .unwrap()
        );
        assert!(
            reconcile_rollup(&client, &database, &mut Claim::new(ROLLUP_RECONCILE_CLAIM))
                .await
                .unwrap()
        );
        assert_eq!(mismatched_groups(&client, &database).await, 0);
        let sum = format!("SELECT sum(requests) FROM {database}.usage_daily");
        assert_eq!(scalar(&client, &sum).await, 32);
        drop_database(&client, &database).await;
    }

    #[tokio::test]
    async fn concurrent_reconciles_count_history_once() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let flusher = flusher(&client, &database);
        flusher
            .insert(&(1..=10).map(record).collect::<Vec<_>>())
            .await
            .unwrap();
        // History in `usage`, nothing rolled up.
        client
            .query(&format!("TRUNCATE TABLE {database}.usage_daily"))
            .execute()
            .await
            .unwrap();
        let [mut first, mut second] = [(); 2].map(|()| Claim::new(ROLLUP_RECONCILE_CLAIM));
        let (a, b) = tokio::join!(
            reconcile_rollup(&client, &database, &mut first),
            reconcile_rollup(&client, &database, &mut second)
        );
        // One reconciles; the other finds the claim taken.
        assert_eq!(
            [a.unwrap(), b.unwrap()]
                .iter()
                .filter(|done| **done)
                .count(),
            1
        );
        let sum = format!("SELECT sum(requests) FROM {database}.usage_daily");
        assert_eq!(scalar(&client, &sum).await, 10);
        // Later starts see the marker; a reconcile run again anyway finds
        // nothing missing.
        assert!(
            reconcile_rollup(&client, &database, &mut Claim::new(ROLLUP_RECONCILE_CLAIM))
                .await
                .unwrap()
        );
        client
            .query(&format!(
                "ALTER TABLE {database}.usage_meta DELETE WHERE startsWith(key, 'rollup_reconcile') \
                 SETTINGS mutations_sync = 2"
            ))
            .execute()
            .await
            .unwrap();
        assert!(
            reconcile_rollup(&client, &database, &mut Claim::new(ROLLUP_RECONCILE_CLAIM))
                .await
                .unwrap()
        );
        assert_eq!(scalar(&client, &sum).await, 10);
        drop_database(&client, &database).await;
    }

    /// Of claims made together exactly one wins, and a claim made after it
    /// loses, even though the winner decided before the claim existed. The
    /// winner keeps the job when it tries again, and once its claim has
    /// lapsed a replica that waited gets it: waiting leaves no claim behind.
    #[tokio::test]
    async fn only_the_earliest_live_claim_wins() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let [mut a, mut b, mut c] = [(); 3].map(|()| Claim::new("test_claim"));
        let (won_a, won_b) = tokio::join!(a.win(&client, &database), b.win(&client, &database));
        let (won_a, won_b) = (won_a.unwrap(), won_b.unwrap());
        assert!(won_a != won_b, "{won_a} {won_b}");
        let (mut winner, mut loser) = if won_a { (a, b) } else { (b, a) };
        assert!(!c.win(&client, &database).await.unwrap());
        assert!(winner.win(&client, &database).await.unwrap());
        assert!(!loser.win(&client, &database).await.unwrap());

        // The winner stops: its claim is no longer renewed.
        let lapsed = winner.held.clone().unwrap();
        for sql in [
            format!(
                "ALTER TABLE {database}.usage_meta DELETE \
                 WHERE key = 'test_claim' AND value = '{lapsed}' SETTINGS mutations_sync = 2"
            ),
            format!(
                "INSERT INTO {database}.usage_meta (key, value, updated_at) \
                 SELECT 'test_claim', '{lapsed}', now64(3) - toIntervalSecond({})",
                CLAIM_LEASE.as_secs()
            ),
        ] {
            client.query(&sql).execute().await.unwrap();
        }
        assert!(loser.win(&client, &database).await.unwrap());
        assert!(!c.win(&client, &database).await.unwrap());
        // And it does not get it back while another has it.
        assert!(!winner.win(&client, &database).await.unwrap());
        drop_database(&client, &database).await;
    }

    #[tokio::test]
    async fn shutdown_inserts_queued_records() {
        let Some((client, database)) = fixture() else {
            return;
        };
        let url = std::env::var("OBLETH_TEST_CLICKHOUSE_URL").unwrap();
        let directory = std::env::temp_dir().join(format!("obleth-sink-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let sink = TelemetrySink::start(
            &url,
            &database,
            "default",
            "",
            wal_path.to_str().unwrap(),
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert!(sink.wait_for_schema(Duration::from_secs(30)).await);
        for id in 1..=30 {
            sink.record(record(id));
        }
        sink.shutdown().await;
        let usage = format!("SELECT count() FROM {database}.usage");
        assert_eq!(scalar(&client, &usage).await, 30);
        assert_eq!(sink.stats().lost(Stream::Usage, Outcome::Spilled), 0);
        drop_database(&client, &database).await;
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// Spill already in the WAL is in ClickHouse by the time shutdown returns,
    /// without waiting for the once-a-second replay to get through it.
    #[tokio::test]
    async fn shutdown_replays_the_wal() {
        let Some((client, database)) = fixture() else {
            return;
        };
        let directory = std::env::temp_dir().join(format!("obleth-sink-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let wal_path = wal_path.to_str().unwrap();
        let spill = wal::Wal::new(wal_path);
        for first in [0u128, 500, 1000, 1500] {
            let batch: Vec<_> = (first + 1..=first + 500).map(record).collect();
            spill.append(&batch).await.unwrap();
        }
        // The process that spilled it is gone.
        drop(spill);
        let url = test_clickhouse_url().unwrap();
        let sink = TelemetrySink::start(
            &url,
            &database,
            "default",
            "",
            wal_path,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert!(sink.wait_for_schema(Duration::from_secs(30)).await);
        sink.shutdown().await;
        let usage = format!("SELECT count() FROM {database}.usage");
        assert_eq!(scalar(&client, &usage).await, 2000);
        assert_eq!(sink.stats().oldest_spill_age(), Duration::ZERO);
        drop_database(&client, &database).await;
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    /// While schema setup is held back, rows spill instead of waiting or
    /// being dropped; once it is applied they replay, every one of them.
    #[tokio::test]
    async fn rows_spill_until_the_schema_is_applied_then_replay() {
        let Some((client, database)) = fixture() else {
            return;
        };
        let directory = std::env::temp_dir().join(format!("obleth-sink-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&directory).await.unwrap();
        let wal_path = directory.join("usage.jsonl");
        let wal_path = wal_path.to_str().unwrap();
        let ready = Arc::new(AtomicBool::new(false));
        let setup = SchemaSetup::new(client.clone(), &database, &ready, wal_path);
        let (release, held) = oneshot::channel::<()>();
        let sink = TelemetrySink::spawn(
            client.clone().with_database(&database),
            ready,
            wal_path,
            Duration::from_millis(100),
            async move {
                let _ = held.await;
                setup.run().await;
            },
        );
        for id in 1..=20 {
            sink.record(record(id));
        }
        let stats = sink.stats();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while stats.lost(Stream::Usage, Outcome::Spilled) < 20
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(stats.lost(Stream::Usage, Outcome::Spilled), 20);
        assert!(!sink.schema_ready());

        release.send(()).unwrap();
        assert!(sink.wait_for_schema(Duration::from_secs(30)).await);
        let usage = format!("SELECT count() FROM {database}.usage");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while scalar(&client, &usage).await < 20 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(scalar(&client, &usage).await, 20);
        assert_eq!(stats.lost(Stream::Usage, Outcome::Dropped), 0);
        drop_database(&client, &database).await;
        let _ = tokio::fs::remove_dir_all(&directory).await;
    }

    #[tokio::test]
    async fn replayed_batch_is_deduplicated() {
        let Some((client, database)) = fixture() else {
            return;
        };
        ensure_schema(&client, &database).await.unwrap();
        let flusher = flusher(&client, &database);
        let batch: Vec<_> = (1..=5).map(record).collect();
        flusher.insert(&batch).await.unwrap();
        // The WAL replays a timed-out insert that ClickHouse had committed.
        flusher.insert(&batch).await.unwrap();
        let usage = format!("SELECT count() FROM {database}.usage");
        assert_eq!(scalar(&client, &usage).await, 5);
        let daily = format!("SELECT sum(requests) FROM {database}.usage_daily");
        assert_eq!(scalar(&client, &daily).await, 5);
        // A different batch is not mistaken for a duplicate.
        flusher.insert(&[record(6)]).await.unwrap();
        assert_eq!(scalar(&client, &usage).await, 6);
        drop_database(&client, &database).await;
    }
}
