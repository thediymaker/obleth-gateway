//! Prometheus metrics for the data plane.
//!
//! Labels are deliberately low-cardinality (admission class + status class only).
//! Per-tenant breakdowns live in ClickHouse, not Prometheus, to avoid a label
//! explosion across thousands of tenants.

use std::sync::atomic::AtomicU64;

use obleth_fairshare::{OrderKind, OrderStats};
use prometheus::core::Collector;
use prometheus::{
    Counter, CounterVec, Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge,
    IntGaugeVec, Opts, Registry, TextEncoder,
};

pub struct Metrics {
    registry: Registry,
    requests: IntCounterVec,
    tokens_in: IntCounter,
    tokens_out: IntCounter,
    pub ttft_ms: Histogram,
    pub total_ms: Histogram,
    in_flight: IntGauge,
    queue_depth: IntGauge,
    fairshare_replicas: IntGauge,
    fairshare_slot_mode: IntGaugeVec,
    fairshare_cluster_in_flight: IntGauge,
    fairshare_held: IntGauge,
    fairshare_affinity: IntCounterVec,
    shared_order: SharedOrder,
    capacity_discovery_models: IntGaugeVec,
    capacity_discovery_servers: IntGaugeVec,
    background_backlog: IntGaugeVec,
    telemetry_rows_lost: IntCounterVec,
    telemetry_spill_age: IntGauge,
    telemetry_wal_writable: IntGauge,
    cache_lookups: IntCounterVec,
    tokens_saved: IntCounter,
    pub(crate) compression_tokens_saved: IntCounter,
    compressor_scores: IntCounterVec,
    mcp_requests: IntCounterVec,
    upstream_attempts: IntCounterVec,
    jwt_verify: IntCounterVec,
    jwks_refresh: IntCounterVec,
    knowledge_retrievals: IntCounterVec,
    auto_routes: IntCounterVec,
    unchecked_admissions: IntCounterVec,
    budget_commits: IntCounterVec,
}

/// The shared order of waiting requests as this replica uses it. Every label
/// is one of a small fixed set.
struct SharedOrder {
    on: IntGauge,
    listening: IntGauge,
    set_aside: IntGauge,
    events: IntCounterVec,
    offers: IntCounterVec,
    voided: IntCounter,
    calls: IntCounterVec,
    script_seconds: CounterVec,
    muted_seconds: Counter,
}

impl SharedOrder {
    fn registered(registry: &Registry) -> Self {
        let opts = |name: &str, help: &str| {
            Opts::new(format!("obleth_fairshare_shared_order{name}"), help)
        };
        let this = SharedOrder {
            on: IntGauge::with_opts(opts(
                "",
                "1 while one order of waiting requests for all gateway replicas decides who goes \
                 next here, 0 while this replica decides by its own queues",
            ))
            .unwrap(),
            listening: IntGauge::with_opts(opts(
                "_listening",
                "1 while this replica hears when the shared order has a slot on offer for it, 0 \
                 while it has to ask for them, or the order is switched off",
            ))
            .unwrap(),
            set_aside: IntGauge::with_opts(opts(
                "_models_set_aside",
                "Models left out of the shared order for now since their requests are too short \
                 and too many for it: this replica decides by its own queues who goes next for \
                 them. The same on every replica, so take the maximum. The log and \
                 /fairshare/live name them",
            ))
            .unwrap(),
            events: IntCounterVec::new(
                opts(
                    "_events_total",
                    "What the shared order of waiting requests did on this replica: left (calls \
                     kept failing in the order itself and this replica went back to its own \
                     queues), set_aside (requests were so short and so many that slots stood \
                     empty for it, and a model with the most of them was left out until there \
                     are fewer), restarted (it was unsure whether a call was applied and reported \
                     afresh) or returned (a slot for a request that had gone was given back)",
                ),
                &["event"],
            )
            .unwrap(),
            offers: IntCounterVec::new(
                opts(
                    "_offers_total",
                    "Slots put on offer to another replica than the one whose call freed them, by \
                     what became of them: taken, lapsed (not collected in time and given to \
                     someone else) or refunded (taken back since the request or the replica had \
                     gone). Counted by the replica whose call found it, so add up all replicas",
                ),
                &["event"],
            )
            .unwrap(),
            voided: IntCounter::with_opts(opts(
                "_lines_voided_total",
                "Times a replica lost the places of all its waiting requests in the shared order, \
                 and lined them up again: it did not collect a slot in time, could not be \
                 reached or had stopped. Counted by the replica whose call found it",
            ))
            .unwrap(),
            calls: IntCounterVec::new(
                opts(
                    "_calls_total",
                    "Calls of this replica to the shared order, by what they are for: turn \
                     (requests that arrived, ended or were given up), poll (only slots on offer, \
                     or changed limits), report (what runs here), seed (who is ahead) or \
                     heartbeat",
                ),
                &["call"],
            )
            .unwrap(),
            script_seconds: CounterVec::new(
                opts(
                    "_script_seconds_total",
                    "Time Redis worked on the calls in obleth_fairshare_shared_order_calls_total \
                     that it answered, during which it does nothing else",
                ),
                &["call"],
            )
            .unwrap(),
            muted_seconds: Counter::with_opts(opts(
                "_muted_seconds_total",
                "Time this replica was told to wait before it lines up its requests in the shared \
                 order again, after it had let slots on offer lapse",
            ))
            .unwrap(),
        };
        let all: [Box<dyn Collector>; 9] = [
            Box::new(this.on.clone()),
            Box::new(this.listening.clone()),
            Box::new(this.set_aside.clone()),
            Box::new(this.events.clone()),
            Box::new(this.offers.clone()),
            Box::new(this.voided.clone()),
            Box::new(this.calls.clone()),
            Box::new(this.script_seconds.clone()),
            Box::new(this.muted_seconds.clone()),
        ];
        for metric in all {
            registry.register(metric).unwrap();
        }
        this
    }

    /// Take over the scheduler's figures; the totals only ever grow.
    fn set(&self, order: &OrderStats) {
        use std::sync::atomic::Ordering::Relaxed;
        self.on.set(i64::from(order.on.load(Relaxed)));
        self.listening.set(i64::from(order.listening.load(Relaxed)));
        self.set_aside.set(order.models_aside().len() as i64);
        let up_to = |counter: &IntCounter, total: &AtomicU64| {
            counter.inc_by(total.load(Relaxed).saturating_sub(counter.get()));
        };
        let up_to_seconds = |counter: &Counter, total: f64| {
            counter.inc_by((total - counter.get()).max(0.0));
        };
        for (event, total) in [
            ("left", &order.left),
            ("set_aside", &order.times_set_aside),
            ("restarted", &order.restarts),
            ("returned", &order.returned),
        ] {
            up_to(&self.events.with_label_values(&[event]), total);
        }
        for (event, total) in [
            ("taken", &order.taken),
            ("lapsed", &order.lapsed),
            ("refunded", &order.refunded),
        ] {
            up_to(&self.offers.with_label_values(&[event]), total);
        }
        up_to(&self.voided, &order.voided);
        for kind in OrderKind::ALL {
            let call = kind.as_str();
            let (calls, us) = (&order.calls[kind as usize], &order.script_us[kind as usize]);
            up_to(&self.calls.with_label_values(&[call]), calls);
            let seconds = us.load(Relaxed) as f64 / 1e6;
            up_to_seconds(&self.script_seconds.with_label_values(&[call]), seconds);
        }
        let muted = order.muted_ms.load(Relaxed) as f64 / 1e3;
        up_to_seconds(&self.muted_seconds, muted);
    }
}

impl Metrics {
    pub fn new() -> Self {
        let registry = Registry::new();

        let requests = IntCounterVec::new(
            Opts::new(
                "obleth_requests_total",
                "Requests by admission class and status class",
            ),
            &["admission", "status"],
        )
        .unwrap();
        let tokens_in =
            IntCounter::with_opts(Opts::new("obleth_input_tokens_total", "Total input tokens"))
                .unwrap();
        let tokens_out = IntCounter::with_opts(Opts::new(
            "obleth_output_tokens_total",
            "Total output tokens",
        ))
        .unwrap();
        let ttft_ms = Histogram::with_opts(
            // Up to two minutes: a reasoning model or a cold backend takes
            // seconds to tens of seconds to the first token, and a quantile
            // past the last finite bucket reads as that bucket's bound.
            HistogramOpts::new("obleth_ttft_ms", "Time to first token (ms)").buckets(vec![
                25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0, 30000.0, 60000.0,
                120000.0,
            ]),
        )
        .unwrap();
        let total_ms = Histogram::with_opts(
            // Up to ten minutes, where generations and the request timeout live.
            HistogramOpts::new("obleth_total_ms", "Total request duration (ms)").buckets(vec![
                50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0, 30000.0, 60000.0,
                120000.0, 300000.0, 600000.0,
            ]),
        )
        .unwrap();
        let in_flight = IntGauge::with_opts(Opts::new(
            "obleth_in_flight",
            "Requests currently in flight",
        ))
        .unwrap();
        let queue_depth = IntGauge::with_opts(Opts::new(
            "obleth_queue_depth",
            "Requests waiting for admission",
        ))
        .unwrap();
        let fairshare_replicas = IntGauge::with_opts(Opts::new(
            "obleth_fairshare_replicas",
            "Live gateway replicas, as this replica last counted them from Redis heartbeats",
        ))
        .unwrap();
        // Labelled by mode only (a fixed set of four), not by model.
        let fairshare_slot_mode = IntGaugeVec::new(
            Opts::new(
                "obleth_fairshare_shared_slots_mode",
                "How this replica enforces the fairshare limits: 1 for the current mode \
                 (local, split, shared or fallback), 0 for the others",
            ),
            &["mode"],
        )
        .unwrap();
        let fairshare_cluster_in_flight = IntGauge::with_opts(Opts::new(
            "obleth_fairshare_cluster_in_flight",
            "In-flight requests across every gateway replica, as the shared slots last \
             reported them; this replica's own count outside shared mode",
        ))
        .unwrap();
        let fairshare_held = IntGauge::with_opts(Opts::new(
            "obleth_fairshare_held_slots",
            "Slots this replica holds for agent sessions' next steps (session affinity)",
        ))
        .unwrap();
        // Labelled by event only (a fixed set of four).
        let fairshare_affinity = IntCounterVec::new(
            Opts::new(
                "obleth_fairshare_affinity_total",
                "What session affinity did on this replica: jump (a request went ahead of an \
                 older one), hold (a slot was held for a session's next step), redeem (the \
                 next step took it) or expire (it was given back unused)",
            ),
            &["event"],
        )
        .unwrap();
        let shared_order = SharedOrder::registered(&registry);
        // Labelled by state only (a fixed set of three), not by model, in
        // keeping with the low-cardinality rule above; per-model detail is in
        // the Management API's capacity discovery view.
        let capacity_discovery_models = IntGaugeVec::new(
            Opts::new(
                "obleth_capacity_discovery_models",
                "Models in the discovered capacity mode, by state: discovered, stale (last value \
                 kept) or fallback (static max_in_flight)",
            ),
            &["state"],
        )
        .unwrap();
        // By state only, like the gauge above; which model's servers could not
        // be read, and why, is in the capacity discovery view.
        let capacity_discovery_servers = IntGaugeVec::new(
            Opts::new(
                "obleth_capacity_discovery_servers",
                "Model servers whose vLLM metrics the last discovery pass read for background \
                 work (read), or could not read (unread: each counts as having all its \
                 sequences free)",
            ),
            &["state"],
        )
        .unwrap();
        // Labelled by upstream model: one series per model with background
        // work waiting, which autoscalers read per model. Bounded by the
        // routes, and a model's series goes when its backlog does.
        let background_backlog = IntGaugeVec::new(
            Opts::new(
                "obleth_background_backlog",
                "Background work waiting at the gateway for an upstream model, across every \
                 replica: batch requests ready to run that no runner has claimed, plus background \
                 requests waiting for a slot. The engines' own metrics do not include it",
            ),
            &["upstream_model"],
        )
        .unwrap();
        let telemetry_rows_lost = IntCounterVec::new(
            Opts::new(
                "obleth_telemetry_rows_lost_total",
                "Accounting rows that did not reach ClickHouse: dropped (lost) or spilled (written to the WAL, replayed later)",
            ),
            &["stream", "outcome"],
        )
        .unwrap();
        let telemetry_spill_age = IntGauge::new(
            "obleth_telemetry_spill_oldest_age_seconds",
            "How long the oldest usage spill on this replica has waited in the WAL for ClickHouse; 0 when none waits",
        )
        .unwrap();
        let telemetry_wal_writable = IntGauge::new(
            "obleth_telemetry_wal_writable",
            "1 when this replica can spill usage to its WAL; 0 when the write test at startup or the last spill failed, so usage is lost while ClickHouse is unreachable",
        )
        .unwrap();
        let cache_lookups = IntCounterVec::new(
            Opts::new(
                "obleth_cache_lookups_total",
                "Response cache lookups by result",
            ),
            &["result"],
        )
        .unwrap();
        let tokens_saved = IntCounter::with_opts(Opts::new(
            "obleth_cache_tokens_saved_total",
            "Tokens served from cache instead of the upstream",
        ))
        .unwrap();
        let compressor_scores = IntCounterVec::new(
            Opts::new(
                "obleth_compressor_scores_total",
                "Calls to the compressor sidecar by outcome: neural (scored), timeout, error, breaker_open (not sent)",
            ),
            &["outcome"],
        )
        .unwrap();
        let compression_tokens_saved = IntCounter::with_opts(Opts::new(
            "obleth_compression_tokens_saved_total",
            "Input tokens saved by the compression boon before upstream dispatch",
        ))
        .unwrap();
        let mcp_requests = IntCounterVec::new(
            Opts::new(
                "obleth_mcp_requests_total",
                "MCP gateway requests by server and status class",
            ),
            &["server", "status"],
        )
        .unwrap();
        let upstream_attempts = IntCounterVec::new(
            Opts::new(
                "obleth_upstream_attempts_total",
                "Upstream dispatch attempts by outcome (success/retry/timeout/failover/exhausted)",
            ),
            &["outcome"],
        )
        .unwrap();
        let jwt_verify = IntCounterVec::new(
            Opts::new(
                "obleth_jwt_verify_total",
                "JWT bearer verification outcomes; not_provisioned/provision_failed are post-verification outcomes counted in addition to ok",
            ),
            &["result"],
        )
        .unwrap();
        let jwks_refresh = IntCounterVec::new(
            Opts::new(
                "obleth_jwks_refresh_total",
                "JWKS fetch outcomes per configured issuer index",
            ),
            &["issuer_index", "result"],
        )
        .unwrap();
        let knowledge_retrievals = IntCounterVec::new(
            Opts::new(
                "obleth_knowledge_retrievals_total",
                "Knowledge retrievals by outcome",
            ),
            &["outcome"],
        )
        .unwrap();
        let auto_routes = IntCounterVec::new(
            Opts::new(
                "obleth_auto_routes_total",
                "auto requests by the model served and why it was chosen",
            ),
            &["model", "reason"],
        )
        .unwrap();

        registry.register(Box::new(requests.clone())).unwrap();
        registry.register(Box::new(tokens_in.clone())).unwrap();
        registry.register(Box::new(tokens_out.clone())).unwrap();
        registry.register(Box::new(ttft_ms.clone())).unwrap();
        registry.register(Box::new(total_ms.clone())).unwrap();
        registry.register(Box::new(in_flight.clone())).unwrap();
        registry.register(Box::new(queue_depth.clone())).unwrap();
        registry
            .register(Box::new(fairshare_replicas.clone()))
            .unwrap();
        registry
            .register(Box::new(fairshare_slot_mode.clone()))
            .unwrap();
        registry
            .register(Box::new(fairshare_cluster_in_flight.clone()))
            .unwrap();
        registry.register(Box::new(fairshare_held.clone())).unwrap();
        registry
            .register(Box::new(fairshare_affinity.clone()))
            .unwrap();
        registry
            .register(Box::new(capacity_discovery_models.clone()))
            .unwrap();
        registry
            .register(Box::new(capacity_discovery_servers.clone()))
            .unwrap();
        registry
            .register(Box::new(background_backlog.clone()))
            .unwrap();
        registry
            .register(Box::new(telemetry_rows_lost.clone()))
            .unwrap();
        registry
            .register(Box::new(telemetry_spill_age.clone()))
            .unwrap();
        registry
            .register(Box::new(telemetry_wal_writable.clone()))
            .unwrap();
        registry.register(Box::new(cache_lookups.clone())).unwrap();
        registry.register(Box::new(tokens_saved.clone())).unwrap();
        registry
            .register(Box::new(compression_tokens_saved.clone()))
            .unwrap();
        registry
            .register(Box::new(compressor_scores.clone()))
            .unwrap();
        registry.register(Box::new(mcp_requests.clone())).unwrap();
        registry
            .register(Box::new(upstream_attempts.clone()))
            .unwrap();
        registry.register(Box::new(jwt_verify.clone())).unwrap();
        registry.register(Box::new(jwks_refresh.clone())).unwrap();
        registry
            .register(Box::new(knowledge_retrievals.clone()))
            .unwrap();
        registry.register(Box::new(auto_routes.clone())).unwrap();
        let unchecked_admissions = IntCounterVec::new(
            Opts::new(
                "obleth_unchecked_admissions_total",
                "Requests admitted without their token rate and budget being checked, because Redis did not answer and the gateway fails open, by scope: tenant or key",
            ),
            &["scope"],
        )
        .unwrap();
        registry
            .register(Box::new(unchecked_admissions.clone()))
            .unwrap();
        let budget_commits = IntCounterVec::new(
            Opts::new(
                "obleth_budget_commits_total",
                "Usage commits to a term budget that Redis did not answer, by scope (tenant or key) and outcome: retried (applied on a later try) or lost (given up; the budget is short of that request's usage)",
            ),
            &["scope", "outcome"],
        )
        .unwrap();
        registry.register(Box::new(budget_commits.clone())).unwrap();

        Metrics {
            registry,
            requests,
            tokens_in,
            tokens_out,
            ttft_ms,
            total_ms,
            in_flight,
            queue_depth,
            fairshare_replicas,
            fairshare_slot_mode,
            fairshare_cluster_in_flight,
            fairshare_held,
            fairshare_affinity,
            shared_order,
            capacity_discovery_models,
            capacity_discovery_servers,
            background_backlog,
            telemetry_rows_lost,
            telemetry_spill_age,
            telemetry_wal_writable,
            cache_lookups,
            tokens_saved,
            compression_tokens_saved,
            compressor_scores,
            mcp_requests,
            upstream_attempts,
            jwt_verify,
            jwks_refresh,
            knowledge_retrievals,
            auto_routes,
            unchecked_admissions,
            budget_commits,
        }
    }

    /// A request admitted with its token rate and budget unchecked, because
    /// Redis did not answer and the gateway fails open. `scope` is `tenant`
    /// or `key`.
    pub fn record_unchecked_admission(&self, scope: &str) {
        self.unchecked_admissions.with_label_values(&[scope]).inc();
    }

    /// A usage commit Redis did not answer, once it is settled: `retried`
    /// when a later try applied it, `lost` when the gateway gave up.
    pub fn record_budget_commit(&self, scope: &str, outcome: &str) {
        self.budget_commits
            .with_label_values(&[scope, outcome])
            .inc();
    }

    /// Record one upstream dispatch attempt outcome. `outcome` is one of
    /// `success`, `retry`, `timeout`, `failover`, or `exhausted`.
    pub fn record_upstream_attempt(&self, outcome: &str) {
        self.upstream_attempts.with_label_values(&[outcome]).inc();
    }

    /// Record an MCP gateway request by server name and HTTP status class.
    pub fn record_mcp(&self, server: &str, status: u16) {
        let status_class = format!("{}xx", status / 100);
        self.mcp_requests
            .with_label_values(&[server, &status_class])
            .inc();
    }

    pub fn record_request(&self, admission: &str, status: u16, input: u32, output: u32) {
        let status_class = format!("{}xx", status / 100);
        self.requests
            .with_label_values(&[admission, &status_class])
            .inc();
        self.tokens_in.inc_by(input as u64);
        self.tokens_out.inc_by(output as u64);
    }

    /// Record a cache lookup result (`hit` or `miss`). On a hit, also credit the
    /// tokens that did not have to be generated by the upstream.
    pub fn record_cache(&self, hit: bool, tokens_saved: u32) {
        self.cache_lookups
            .with_label_values(&[if hit { "hit" } else { "miss" }])
            .inc();
        if hit {
            self.tokens_saved.inc_by(tokens_saved as u64);
        }
    }

    pub fn record_compression_saved(&self, saved: u32) {
        self.compression_tokens_saved.inc_by(saved as u64);
    }

    /// One compressor sidecar call ended with `outcome` (a `ScoreOutcome` name).
    pub fn record_compressor_score(&self, outcome: &str) {
        self.compressor_scores.with_label_values(&[outcome]).inc();
    }

    pub fn set_gauges(&self, in_flight: i64, queue_depth: i64) {
        self.in_flight.set(in_flight);
        self.queue_depth.set(queue_depth);
    }

    /// Bring the exported loss counters up to the sink's running totals. The
    /// ledger only grows, so each scrape adds the difference since the last.
    pub fn record_telemetry_losses(&self, stats: &obleth_telemetry::TelemetryStats) {
        for (stream, outcome, total) in stats.losses() {
            let counter = self
                .telemetry_rows_lost
                .with_label_values(&[stream.name(), outcome.name()]);
            let exported = counter.get();
            if total > exported {
                counter.inc_by(total - exported);
            }
        }
    }

    /// Export how long the oldest usage spill has waited for replay, and
    /// whether usage can be spilled at all.
    pub fn set_telemetry_wal(&self, stats: &obleth_telemetry::TelemetryStats) {
        self.telemetry_wal_writable
            .set(i64::from(stats.wal_writable()));
        self.telemetry_spill_age
            .set(stats.oldest_spill_age().as_secs() as i64);
    }

    /// Export the background backlog per upstream model. A model missing
    /// from `backlog` has none: its series is removed rather than left at
    /// its last value.
    pub fn set_background_backlog(&self, backlog: &std::collections::HashMap<String, i64>) {
        use prometheus::core::Collector;
        for family in self.background_backlog.collect() {
            for metric in family.get_metric() {
                let Some(model) = metric.get_label().first().map(|l| l.value()) else {
                    continue;
                };
                if !backlog.contains_key(model) {
                    let _ = self.background_backlog.remove_label_values(&[model]);
                }
            }
        }
        for (model, n) in backlog {
            self.background_backlog
                .with_label_values(&[model.as_str()])
                .set(*n);
        }
    }

    pub fn set_fairshare_replicas(&self, replicas: i64) {
        self.fairshare_replicas.set(replicas);
    }

    pub fn set_fairshare_slot_mode(
        &self,
        mode: obleth_fairshare::SlotMode,
        cluster_in_flight: i64,
    ) {
        for m in obleth_fairshare::SlotMode::ALL {
            self.fairshare_slot_mode
                .with_label_values(&[m.as_str()])
                .set(i64::from(m == mode));
        }
        self.fairshare_cluster_in_flight.set(cluster_in_flight);
    }

    /// Mirror the scheduler's session affinity figures: the held slots now,
    /// and its running totals, which only ever grow.
    pub fn set_session_affinity(&self, held: i64, totals: &obleth_fairshare::AffinityStats) {
        use std::sync::atomic::Ordering;
        self.fairshare_held.set(held);
        for (event, total) in [
            ("jump", &totals.jumps),
            ("hold", &totals.holds),
            ("redeem", &totals.redeemed),
            ("expire", &totals.expired),
        ] {
            let counter = self.fairshare_affinity.with_label_values(&[event]);
            let total = total.load(Ordering::Relaxed);
            counter.inc_by(total.saturating_sub(counter.get()));
        }
    }

    /// Mirror how this replica gets on with the shared order of waiting
    /// requests; the totals only ever grow.
    pub fn set_shared_order(&self, order: &OrderStats) {
        self.shared_order.set(order);
    }

    pub fn set_capacity_discovery_models(&self, state: &str, count: i64) {
        self.capacity_discovery_models
            .with_label_values(&[state])
            .set(count);
    }

    pub fn set_capacity_discovery_servers(&self, read: i64, unread: i64) {
        self.capacity_discovery_servers
            .with_label_values(&["read"])
            .set(read);
        self.capacity_discovery_servers
            .with_label_values(&["unread"])
            .set(unread);
    }

    pub fn record_jwt_verify(&self, result: &str) {
        self.jwt_verify.with_label_values(&[result]).inc();
    }

    pub fn record_jwks_refresh(&self, issuer_idx: usize, result: &str) {
        self.jwks_refresh
            .with_label_values(&[&issuer_idx.to_string(), result])
            .inc();
    }

    /// Record one knowledge-boon retrieval attempt. `outcome` is one of the
    /// fixed set `hit`/`miss`/`no_query`/`error`/`no_window` — nothing
    /// request-derived (collection id, model, tenant, query text) may ever
    /// become a label
    /// here; per-tenant/per-collection breakdowns live in ClickHouse.
    pub fn record_knowledge_retrieval(&self, outcome: &str) {
        self.knowledge_retrievals
            .with_label_values(&[outcome])
            .inc();
    }

    /// Record an `auto` pick. `model` is a registered model name (operator
    /// configured, so bounded); `reason` is a sticky reason, or `per_turn`
    /// when stickiness is off.
    pub fn record_auto_route(&self, model: &str, reason: &str) {
        self.auto_routes.with_label_values(&[model, reason]).inc();
    }

    pub fn encode(&self) -> String {
        let encoder = TextEncoder::new();
        encoder
            .encode_to_string(&self.registry.gather())
            .unwrap_or_default()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_compression_savings() {
        let m = Metrics::new();
        m.record_compression_saved(120);
        m.record_compression_saved(30);
        // Exposed via the gather/encode path; assert the counter value directly.
        assert_eq!(m.compression_tokens_saved.get(), 150);
    }

    #[test]
    fn long_requests_land_in_finite_buckets() {
        let m = Metrics::new();
        m.ttft_ms.observe(12_000.0);
        m.total_ms.observe(45_000.0);
        let text = m.encode();
        assert!(
            text.contains("obleth_ttft_ms_bucket{le=\"30000\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("obleth_total_ms_bucket{le=\"60000\"} 1"),
            "{text}"
        );
    }

    #[test]
    fn telemetry_losses_render_as_counters_that_only_grow() {
        use obleth_telemetry::{Outcome, Stream, TelemetryStats};
        let m = Metrics::new();
        let stats = TelemetryStats::default();
        stats.lose(Stream::Usage, Outcome::Spilled, 3);
        stats.lose(Stream::Spans, Outcome::Dropped, 2);
        m.record_telemetry_losses(&stats);
        // A second scrape with unchanged totals adds nothing.
        m.record_telemetry_losses(&stats);
        let text = m.encode();
        assert!(
            text.contains("# TYPE obleth_telemetry_rows_lost_total counter"),
            "{text}"
        );
        let value = |stream: &str, outcome: &str| {
            text.lines()
                .find(|l| {
                    l.starts_with("obleth_telemetry_rows_lost_total{")
                        && l.contains(stream)
                        && l.contains(outcome)
                })
                .map(|l| l.rsplit(' ').next().unwrap().to_string())
        };
        assert_eq!(
            value("stream=\"usage\"", "outcome=\"spilled\"").as_deref(),
            Some("3")
        );
        assert_eq!(
            value("stream=\"spans\"", "outcome=\"dropped\"").as_deref(),
            Some("2")
        );
        assert_eq!(
            value("stream=\"usage\"", "outcome=\"dropped\"").as_deref(),
            Some("0")
        );
        m.set_telemetry_wal(&stats);
        assert!(
            m.encode()
                .contains("obleth_telemetry_spill_oldest_age_seconds 0"),
            "nothing waits"
        );
    }

    #[test]
    fn jwt_counters_render() {
        let m = Metrics::new();
        m.record_jwt_verify("ok");
        m.record_jwt_verify("expired");
        m.record_jwks_refresh(0, "ok");
        let text = m.encode();
        assert!(text.contains("obleth_jwt_verify_total{result=\"ok\"} 1"));
        assert!(text.contains("obleth_jwt_verify_total{result=\"expired\"} 1"));
        assert!(text.contains("obleth_jwks_refresh_total{issuer_index=\"0\",result=\"ok\"} 1"));
    }

    #[test]
    fn fairshare_replicas_gauge_renders() {
        let m = Metrics::new();
        m.set_fairshare_replicas(3);
        assert!(m.encode().contains("obleth_fairshare_replicas 3"));
    }

    #[test]
    fn fairshare_slot_mode_marks_only_the_current_mode() {
        let m = Metrics::new();
        m.set_fairshare_slot_mode(obleth_fairshare::SlotMode::Shared, 12);
        let text = m.encode();
        assert!(text.contains("obleth_fairshare_shared_slots_mode{mode=\"shared\"} 1"));
        assert!(text.contains("obleth_fairshare_shared_slots_mode{mode=\"fallback\"} 0"));
        assert!(text.contains("obleth_fairshare_cluster_in_flight 12"));
        m.set_fairshare_slot_mode(obleth_fairshare::SlotMode::Fallback, 3);
        let text = m.encode();
        assert!(text.contains("obleth_fairshare_shared_slots_mode{mode=\"shared\"} 0"));
        assert!(text.contains("obleth_fairshare_shared_slots_mode{mode=\"fallback\"} 1"));
    }

    #[test]
    fn session_affinity_figures_render() {
        use std::sync::atomic::Ordering;
        let m = Metrics::new();
        let totals = obleth_fairshare::AffinityStats::default();
        totals.holds.store(5, Ordering::Relaxed);
        totals.redeemed.store(4, Ordering::Relaxed);
        m.set_session_affinity(2, &totals);
        totals.holds.store(7, Ordering::Relaxed);
        m.set_session_affinity(1, &totals);
        let text = m.encode();
        assert!(text.contains("obleth_fairshare_held_slots 1"));
        assert!(text.contains("obleth_fairshare_affinity_total{event=\"hold\"} 7"));
        assert!(text.contains("obleth_fairshare_affinity_total{event=\"redeem\"} 4"));
        assert!(text.contains("obleth_fairshare_affinity_total{event=\"expire\"} 0"));
    }

    #[test]
    fn shared_order_figures_render() {
        use std::sync::atomic::Ordering;
        let m = Metrics::new();
        let order = obleth_fairshare::OrderStats::default();
        m.set_shared_order(&order);
        assert!(m.encode().contains("obleth_fairshare_shared_order 0"));
        order.on.store(true, Ordering::Relaxed);
        order.left.store(2, Ordering::Relaxed);
        m.set_shared_order(&order);
        order.restarts.store(3, Ordering::Relaxed);
        order.times_set_aside.store(4, Ordering::Relaxed);
        *order.set_aside.lock().unwrap() = vec!["embeddings".into(), "rerank".into()];
        m.set_shared_order(&order);
        let text = m.encode();
        assert!(text.contains("obleth_fairshare_shared_order 1"));
        assert!(text.contains("obleth_fairshare_shared_order_models_set_aside 2"));
        let events = "obleth_fairshare_shared_order_events_total";
        assert!(text.contains(&format!("{events}{{event=\"left\"}} 2")));
        assert!(text.contains(&format!("{events}{{event=\"restarted\"}} 3")));
        assert!(text.contains(&format!("{events}{{event=\"returned\"}} 0")));
        assert!(text.contains(&format!("{events}{{event=\"set_aside\"}} 4")));
    }

    #[test]
    fn shared_order_calls_and_offers_render() {
        use std::sync::atomic::Ordering::Relaxed;
        let m = Metrics::new();
        let order = OrderStats::default();
        order.listening.store(true, Relaxed);
        order.taken.store(5, Relaxed);
        order.lapsed.store(2, Relaxed);
        order.refunded.store(1, Relaxed);
        order.voided.store(3, Relaxed);
        order.muted_ms.store(1_500, Relaxed);
        order.calls[OrderKind::Turn as usize].store(40, Relaxed);
        order.script_us[OrderKind::Turn as usize].store(12_500, Relaxed);
        order.calls[OrderKind::Heartbeat as usize].store(4, Relaxed);
        // Totals are taken over, not added up at every scrape.
        m.set_shared_order(&order);
        m.set_shared_order(&order);
        let text = m.encode();
        for line in [
            "_listening 1",
            "_offers_total{event=\"taken\"} 5",
            "_offers_total{event=\"lapsed\"} 2",
            "_offers_total{event=\"refunded\"} 1",
            "_lines_voided_total 3",
            "_muted_seconds_total 1.5",
            "_calls_total{call=\"turn\"} 40",
            "_calls_total{call=\"poll\"} 0",
            "_calls_total{call=\"report\"} 0",
            "_calls_total{call=\"seed\"} 0",
            "_calls_total{call=\"heartbeat\"} 4",
            "_script_seconds_total{call=\"turn\"} 0.0125",
        ] {
            let line = format!("\nobleth_fairshare_shared_order{line}\n");
            assert!(text.contains(&line), "{line}");
        }
    }

    #[test]
    fn capacity_discovery_gauge_renders_per_state() {
        let m = Metrics::new();
        m.set_capacity_discovery_models("discovered", 4);
        m.set_capacity_discovery_models("fallback", 1);
        let text = m.encode();
        assert!(text.contains("obleth_capacity_discovery_models{state=\"discovered\"} 4"));
        assert!(text.contains("obleth_capacity_discovery_models{state=\"fallback\"} 1"));
        m.set_capacity_discovery_servers(41, 2);
        let text = m.encode();
        assert!(text.contains("obleth_capacity_discovery_servers{state=\"read\"} 41"));
        assert!(text.contains("obleth_capacity_discovery_servers{state=\"unread\"} 2"));
    }

    #[test]
    fn background_backlog_drops_models_with_none_left() {
        use std::collections::HashMap;
        let m = Metrics::new();
        m.set_background_backlog(&HashMap::from([("a".into(), 7), ("b".into(), 3)]));
        let text = m.encode();
        assert!(text.contains("obleth_background_backlog{upstream_model=\"a\"} 7"));
        assert!(text.contains("obleth_background_backlog{upstream_model=\"b\"} 3"));
        m.set_background_backlog(&HashMap::from([("b".into(), 1)]));
        let text = m.encode();
        assert!(!text.contains("upstream_model=\"a\""));
        assert!(text.contains("obleth_background_backlog{upstream_model=\"b\"} 1"));
    }
}
