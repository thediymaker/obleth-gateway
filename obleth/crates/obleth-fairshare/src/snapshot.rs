//! The serde snapshot types a fairshare view is reported in.

use std::sync::Mutex;

use super::*;
use crate::cluster::{OrderLive, OrderTally};

/// Live counters for metrics/dashboards.
#[derive(Debug, Default)]
pub struct Stats {
    /// This replica's in-flight requests.
    pub in_flight: AtomicUsize,
    pub queued: AtomicI64,
    /// Live gateway replicas.
    pub replicas: AtomicUsize,
    pub(crate) mode: AtomicU8,
    /// Cluster-wide in-flight requests as last reported by the shared slot
    /// backend. Meaningful only in [`SlotMode::Shared`].
    pub cluster_in_flight: AtomicUsize,
    /// Slots this replica holds for sessions' next steps, across every pool.
    pub held: AtomicUsize,
    /// What session affinity did, as running totals.
    pub affinity: Arc<AffinityStats>,
    /// The cluster's order as this replica uses it.
    pub order: OrderStats,
}

/// How this replica gets on with the cluster's order (see [`cluster`]).
#[derive(Debug, Default)]
pub struct OrderStats {
    /// It wants to take part, and its heartbeat should say so. Not without
    /// [`SharedSlotsConfig::shared_order`], nor for a while after calls kept
    /// failing in the order itself.
    pub takes_part: AtomicBool,
    /// Told when that changes, and when the order stops deciding here: the
    /// next heartbeat should not wait for its turn. While some replicas are
    /// in the order and one is not, they get every slot that comes free.
    pub changed: tokio::sync::Notify,
    /// The order decides who goes next here.
    pub on: AtomicBool,
    /// It hears when a slot is on offer to it ([`FairShare::poke`]).
    pub listening: AtomicBool,
    /// Times it left because calls kept failing in the order itself.
    pub left: AtomicU64,
    /// Times it set a model aside, whose requests were more than the backend
    /// could keep in order.
    pub times_set_aside: AtomicU64,
    /// The models set aside now, by whichever replica, sorted: who goes next
    /// there each replica decides by itself. `*` stands for all.
    pub set_aside: Mutex<Vec<String>>,
    /// Times it was unsure whether a call was applied, and started over.
    pub restarts: AtomicU64,
    /// Slots given to a request that had gone, and given back.
    pub returned: AtomicU64,
    /// What this replica's calls and heartbeats did with offers and lines,
    /// whoever's they were ([`OrderTally`]): added up over the replicas, each
    /// counts once.
    pub taken: AtomicU64,
    pub lapsed: AtomicU64,
    pub refunded: AtomicU64,
    pub voided: AtomicU64,
    /// Calls sent and how long the backend worked on those it answered, in
    /// µs, each by [`OrderKind`].
    pub calls: [AtomicU64; OrderKind::ALL.len()],
    pub script_us: [AtomicU64; OrderKind::ALL.len()],
    /// How long, in ms, it was told together to wait before it lines up
    /// again, after it had let offers lapse.
    pub muted_ms: AtomicU64,
    /// It is configured to take part ([`SharedSlotsConfig::shared_order`]).
    pub(crate) wanted: AtomicBool,
    /// Why it does not at the moment: [`PartState`] as a number.
    pub(crate) part: AtomicU8,
}

/// What a call to the cluster's order is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderKind {
    /// Requests that arrived, ended or were given up, and what is on offer.
    Turn,
    /// Only what is on offer, or changed limits.
    Poll,
    /// What runs here, to start over.
    Report,
    /// Who is ahead, to start a pool's order from.
    Seed,
    /// The heartbeat, which does the order's housekeeping.
    Heartbeat,
}

impl OrderKind {
    pub const ALL: [OrderKind; 5] = [
        OrderKind::Turn,
        OrderKind::Poll,
        OrderKind::Report,
        OrderKind::Seed,
        OrderKind::Heartbeat,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            OrderKind::Turn => "turn",
            OrderKind::Poll => "poll",
            OrderKind::Report => "report",
            OrderKind::Seed => "seed",
            OrderKind::Heartbeat => "heartbeat",
        }
    }
}

/// Whether a replica that is configured to take part in the cluster's order
/// does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    #[default]
    TakesPart,
    /// Calls kept failing in the order itself.
    Failing,
}

/// Which order the waiting requests of the cluster are served in, as one
/// replica sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OrderState {
    /// Each replica serves its own queue: one order for all is not
    /// configured here.
    #[default]
    Off,
    /// One replica is live, and its queue is the only one.
    Alone,
    /// One order for all replicas decides who goes next.
    On,
    /// Every live replica takes part, and this one goes over to the order.
    Starting,
    /// This many live replicas take no part: they are of an earlier release,
    /// have the order switched off or order by another algorithm.
    Waiting(usize),
    /// A replica left the order since its calls kept failing.
    Failing,
    /// The shared backend does not answer.
    Unavailable,
}

impl OrderState {
    pub fn as_str(self) -> &'static str {
        match self {
            OrderState::Off => "off",
            OrderState::Alone => "alone",
            OrderState::On => "on",
            OrderState::Starting => "starting",
            OrderState::Waiting(_) => "waiting",
            OrderState::Failing => "failing",
            OrderState::Unavailable => "unavailable",
        }
    }
}

impl OrderStats {
    pub(crate) fn called(&self, kind: OrderKind) {
        self.calls[kind as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// The backend answered a call of this kind.
    pub(crate) fn answered(&self, kind: OrderKind, tally: &OrderTally, script_us: u64) {
        self.script_us[kind as usize].fetch_add(script_us, Ordering::Relaxed);
        for (total, n) in [
            (&self.taken, tally.taken),
            (&self.lapsed, tally.lapsed),
            (&self.refunded, tally.refunded),
            (&self.voided, tally.voided),
        ] {
            total.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// The backend answered a heartbeat of the order.
    pub fn heartbeat(&self, answer: &OrderLive) {
        self.called(OrderKind::Heartbeat);
        self.answered(OrderKind::Heartbeat, &answer.tally, answer.script_us);
    }

    /// The models that are left out of the order now.
    pub fn models_aside(&self) -> Vec<String> {
        self.set_aside.lock().unwrap().clone()
    }

    /// Whether this replica takes part, if it is configured to.
    pub(crate) fn part(&self) -> Option<PartState> {
        let states = [PartState::TakesPart, PartState::Failing];
        let part = states[usize::from(self.part.load(Ordering::Relaxed))];
        self.wanted.load(Ordering::Relaxed).then_some(part)
    }
}

impl Stats {
    /// How this replica is enforcing the configured limits.
    pub fn mode(&self) -> SlotMode {
        SlotMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    /// Which order decides who goes next, and why it is not the cluster's if
    /// that is configured, as far as this replica knows by itself. The
    /// others' part in it is in [`ClusterSnapshot::order`].
    pub fn order_state(&self) -> OrderState {
        match self.order.part() {
            None => OrderState::Off,
            Some(_) if self.replicas.load(Ordering::Relaxed) <= 1 => OrderState::Alone,
            Some(_) if self.mode() != SlotMode::Shared => OrderState::Unavailable,
            Some(_) if self.order.on.load(Ordering::Relaxed) => OrderState::On,
            Some(PartState::Failing) => OrderState::Failing,
            Some(PartState::TakesPart) => OrderState::Starting,
        }
    }
}

/// Per-group scheduler view for dashboards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupFairshare {
    pub name: String,
    pub weight: i64,
    pub in_flight: usize,
    pub queued: usize,
    pub slot_cap: usize,
    /// Occupancy above this group's apportioned cap, i.e. slots borrowed from
    /// siblings that were leaving capacity idle.
    pub borrowed: usize,
    /// The score the scheduler ranks the group by, as a tenant's: the service
    /// billed to its tenants plus where the group was placed on joining. Not
    /// the sum of the tenant rows' `served_tokens`.
    pub served_tokens: f64,
    pub share_score: f64,
    pub weight_share: f64,
}

/// Per-tenant scheduler view for dashboards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantFairshare {
    pub tenant_id: Uuid,
    pub fairshare_group: String,
    pub weight: i64,
    /// Per-model in-flight ceiling for this tenant, when one is set, as this
    /// replica enforces it: the configured value, cluster-wide, in shared and
    /// local mode, its share of it in split mode.
    #[serde(default)]
    pub max_in_flight: Option<usize>,
    pub in_flight: usize,
    pub queued: usize,
    /// The score the scheduler ranks the tenant by: service in this busy
    /// period plus the virtual time it was placed at on joining. Summed over
    /// replicas in a cluster view.
    pub served_tokens: f64,
    pub share_score: f64,
    pub weight_share: f64,
}

/// Per-key scheduler view for dashboards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFairshare {
    pub key_id: Uuid,
    pub tenant_id: Uuid,
    pub weight: i64,
    /// The key's per-model cap as this replica enforces it (see
    /// [`TenantFairshare::max_in_flight`]).
    #[serde(default)]
    pub max_in_flight: Option<usize>,
    pub in_flight: usize,
    pub queued: usize,
    pub served_tokens: f64,
    pub share_score: f64,
    /// Share of the whole pool: the tenant's `weight_share` split across the
    /// tenant's active keys by key weight.
    pub weight_share: f64,
    /// Set when this entry is one end user of a key with per-end-user
    /// fairshare, so `key_id` is derived rather than a real key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_user: Option<EndUser>,
}

/// One model's scheduling pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPoolFairshare {
    pub model: String,
    /// Slots this replica enforces: `configured_cap` in shared and local
    /// mode, its share of it in split mode.
    pub cap: usize,
    /// The pool size as configured (the model's `max_in_flight`, its
    /// discovered size, or the gateway default): the cluster-wide size.
    #[serde(default)]
    pub configured_cap: usize,
    /// This replica's in-flight requests in the pool.
    pub in_flight: usize,
    /// The pool slots those requests hold here: `in_flight` for an
    /// interactive pool; in a background pool a request with a long prompt
    /// holds several (see [`background_slots`]), and the pool's cap counts
    /// slots.
    #[serde(default)]
    pub slots: usize,
    /// Cluster-wide slots held in the pool as last reported by the shared
    /// slot backend (requests, apart from background pools; see `slots`);
    /// `None` outside shared mode or before this replica has heard.
    #[serde(default)]
    pub cluster_in_flight: Option<usize>,
    pub queued: usize,
    pub borrowed: usize,
    /// Slots held for sessions' next steps (counted in `in_flight`).
    #[serde(default)]
    pub held: usize,
    pub groups: Vec<GroupFairshare>,
    pub tenants: Vec<TenantFairshare>,
    pub keys: Vec<KeyFairshare>,
}

/// Point-in-time fairshare state across all pools.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FairshareSnapshot {
    pub algorithm: String,
    /// Total in-flight ceiling across all pools, as this replica enforces it:
    /// `configured_max_in_flight` in shared and local mode, its share of it
    /// in split mode.
    pub max_in_flight: usize,
    /// The ceiling as configured: the cluster-wide value.
    #[serde(default)]
    pub configured_max_in_flight: usize,
    /// Live gateway replicas.
    #[serde(default = "one")]
    pub replicas: usize,
    /// How this replica is enforcing the configured limits: `local`,
    /// `split`, `shared` or `fallback` (see [`SlotMode`]).
    #[serde(default = "local_mode")]
    pub mode: String,
    /// Whether shared slots are configured on this replica, whatever the
    /// current mode.
    #[serde(default)]
    pub shared_slots: bool,
    /// Cluster-wide in-flight requests across every pool as last reported by
    /// the shared slot backend; `None` outside shared mode.
    #[serde(default)]
    pub cluster_in_flight: Option<usize>,
    /// Configured default pool size.
    pub default_model_max_in_flight: usize,
    pub global_in_flight: usize,
    pub global_queued: usize,
    pub global_borrowed: usize,
    pub pools: Vec<ModelPoolFairshare>,
    /// Live in-flight request count per model name (models with at least one
    /// in-flight request). Read by the `auto` router.
    #[serde(default)]
    pub model_in_flight: HashMap<String, usize>,
    #[serde(default)]
    pub model_queued: HashMap<String, usize>,
}

/// Serde default for [`FairshareSnapshot::replicas`].
fn one() -> usize {
    1
}

/// Serde default for [`FairshareSnapshot::mode`].
fn local_mode() -> String {
    SlotMode::Local.as_str().into()
}
