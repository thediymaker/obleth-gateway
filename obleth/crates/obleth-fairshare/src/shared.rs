//! Cluster-wide admission slots shared by every gateway replica.
//!
//! Unless the replicas share one order (below), each keeps its own fair
//! queue and decides locally which waiter goes next. With shared slots on, a
//! waiter the local scheduler picks is admitted only once a [`SharedSlots`]
//! backend (Redis in the gateway) has atomically taken a slot for it against
//! the cluster-wide counters: the model's pool, the global ceiling, and the
//! tenant's and key's caps in that pool. The caps passed are the configured
//! values, never divided by the replica count, so one replica can use a
//! model's whole pool while the others are idle and the fleet as a whole
//! still never exceeds it.
//!
//! The backend tracks what each replica holds, so a crashed replica's slots
//! can be reclaimed once its heartbeat expires, and each replica periodically
//! re-asserts its true holdings ([`SharedSlots::reconcile`]) to repair drift
//! from a lost release. When the backend fails, the scheduler falls back to
//! the per-replica split (`ceil(configured / replicas)`) until a reconcile
//! succeeds again.
//!
//! Without a shared order, ordering is fair within a replica. Across
//! replicas a freed slot goes to whichever replica acquires it first;
//! releases wake the others promptly (see [`crate::FairShare::wake`]) and a
//! short jittered retry covers a lost wakeup. With one
//! ([`SharedSlots::order`]) no replica claims a slot: the backend keeps
//! everyone waiting in one order and gives the slots out itself (see
//! [`crate::cluster`]).
//!
//! With session affinity, a finished step's slot can be held for the
//! session's next step ([`SharedSlots::hold`]). A hold leaves its replica's
//! holdings but still counts against every limit, and the next claim naming
//! it, from whichever replica the step reached, takes it over. A hold nobody
//! takes is freed when it runs out, like the holdings of a dead replica.
//!
//! The backend also carries each replica's [`ReplicaView`], a compact copy
//! of its scheduler state published every [`SharedSlotsConfig::view_interval`]
//! while more than one replica is live, so dashboards can show the queues and
//! shares of the whole fleet (see [`crate::view`]). That is off the request
//! path and never affects admission.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use obleth_config::FairshareAlgorithm;
use uuid::Uuid;

use crate::cluster::{
    ClusterOrder, OrderAnswer, OrderCaller, OrderConfig, OrderExchange, OrderRelease, OrderUsage,
    OrderWaiter, CLAIM_WAITS_MS,
};
use crate::order::OrderSeed;
use crate::view::{PeerView, PeerViews, ReplicaView};
use crate::{FairShare, Instant, PoolKey};

/// How long a refused claim marks its pool (or the ceiling) as waited on,
/// as the Redis backend does.
const WAIT_MARK: Duration = Duration::from_secs(1);

/// A boxed, sendable future returned by [`SharedSlots`] operations.
pub type SlotFuture<T> = Pin<Box<dyn Future<Output = Result<T, SlotError>> + Send + 'static>>;

/// A backend operation that failed or timed out. Any error puts the
/// scheduler in fallback mode until a reconcile succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotError(pub String);

impl std::fmt::Display for SlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SlotError {}

/// One slot to take, with every cluster-wide limit it must fit under. All
/// caps are the configured values, not a replica's share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotClaim {
    /// The pool's stable id (see [`crate::PoolKey::slot_id`]).
    pub pool: String,
    pub tenant: Uuid,
    pub key: Uuid,
    /// Slots the claim takes in its pool: one, or more for background work
    /// with a long prompt (see [`crate::background_slots`]). The global,
    /// tenant and key counts take one whatever this is. A claim bigger than
    /// the room left fits only while its pool holds nothing, so a request
    /// larger than the whole share can still run alone.
    pub slots: usize,
    pub pool_cap: usize,
    pub global_cap: usize,
    /// The same model's other pool (see [`crate::PoolKey::sibling`]): its
    /// count is added to this pool's when checking `pool_cap`, since both
    /// draw on the same upstream capacity.
    pub sibling: Option<String>,
    /// A background claim: a refusal marks only its own pool as waited on,
    /// never the global ceiling, so a freed slot wakes background waiters
    /// without changing anything for interactive callers (their pool's
    /// session-affinity holds look at their own pool's mark).
    pub background: bool,
    pub tenant_cap: Option<usize>,
    pub key_cap: Option<usize>,
    /// The id of a slot held for this request's session ([`SlotHold::id`]):
    /// if it is still held, the claim takes it over instead of a new slot.
    pub hold: Option<String>,
    /// Take only the held slot: with none held under `hold`, take nothing
    /// and mark nothing as waited on.
    pub redeem_only: bool,
    /// A request for the pool has waited too long to keep yielding to held
    /// slots: the pool's other held slots are freed first, and none is held
    /// there while such claims keep coming.
    pub starving: bool,
    /// The slots of the model's pool kept for background work while it waits
    /// ([`crate::background_floor`]). A background claim may take a slot
    /// while its pool holds fewer, even while an interactive request waits;
    /// an interactive claim leaves that many free for its background pool
    /// while that pool is marked as waited on. 0: none, as before.
    pub floor: usize,
    /// The model's whole pool, interactive and background together: what a
    /// background claim under its floor is checked against, since its own
    /// `pool_cap` is only its share.
    pub model_cap: usize,
}

/// A finished request's slot to keep for its session's next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotHold {
    /// The same on every replica for one session in one pool.
    pub id: String,
    pub ttl: Duration,
    /// The most slots the pool may have held at once, cluster-wide.
    pub max_held: usize,
    /// How long ago the finished request arrived. It chained onto the
    /// session's previous step, and so is worth holding for, if it arrived
    /// within `ttl` of that step finishing, on whichever replica.
    pub arrived_ago: Duration,
    /// How long the backend remembers when the session's step finished, for
    /// the next step's check.
    pub remember: Duration,
    /// The most holds in a row a session may have while some replica waits
    /// for the pool. Then its slot is released, so waiters on other replicas
    /// get their turn; a release, or a hold while nobody waits, starts the
    /// count again.
    pub max_run: u32,
}

/// A held slot to give back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRelease {
    pub pool: String,
    pub tenant: Uuid,
    pub key: Uuid,
    /// The pool slots its claim took ([`SlotClaim::slots`]). Only a
    /// one-slot request can be held for a session's next step; a hold of
    /// more is released instead.
    pub slots: usize,
    /// The same model's other pool: a freed slot is room for its waiters
    /// too, so they are woken as well.
    pub sibling: Option<String>,
}

/// Which cluster-wide limit refused a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotDenial {
    Pool,
    Global,
    Tenant,
    Key,
}

/// The answer to a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireOutcome {
    Granted,
    /// The claim took over the slot held under its `hold` id.
    Redeemed,
    /// A `redeem_only` claim found no slot held for it.
    NotHeld,
    Denied(SlotDenial),
    /// The backend does not count this replica as live (its heartbeat
    /// expired), so it must not take slots until it has re-registered and
    /// reconciled.
    NotRegistered,
}

/// Cluster-wide occupancy after an operation: the claim's pool, and every
/// pool together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClusterCounts {
    pub pool: usize,
    pub global: usize,
}

/// What this replica holds in one pool, for [`SharedSlots::reconcile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoolHoldings {
    pub pool: String,
    /// Requests: what the global count holds for the pool.
    pub in_flight: usize,
    /// Slots the requests take in the pool: `in_flight`, or more where
    /// background requests hold several each.
    pub slots: usize,
    pub tenants: Vec<(Uuid, usize)>,
    pub keys: Vec<(Uuid, usize)>,
}

impl PoolHoldings {
    /// Whether these are a background pool's holdings, which also count
    /// their requests apart from their slots.
    pub fn is_background(&self) -> bool {
        PoolKey::from_slot_id(&self.pool).is_some_and(|k| k.is_background())
    }
}

/// The answer to a reconcile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The backend now records exactly the holdings sent.
    Synced,
    /// The replica is not live in the backend yet; nothing was written.
    NotRegistered,
}

/// Under which epoch a replica calls the cluster's order, and what it takes
/// the order to be ordered by (see [`crate::cluster`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderBy {
    pub algorithm: FairshareAlgorithm,
    pub epoch: u64,
}

/// One call of the cluster's order: a method of [`ClusterOrder`], a script
/// of the Redis backend.
#[derive(Debug, Clone, PartialEq)]
pub enum OrderCall {
    Arrive {
        pool: String,
        config: OrderConfig,
        /// At most [`ORDER_BATCH`], as in `Leave`.
        waiters: Vec<OrderWaiter>,
    },
    Release(Box<OrderRelease>),
    Leave(Vec<u64>),
    /// The three above together.
    Exchange(Box<OrderExchange>),
    Poll {
        configs: Vec<(String, OrderConfig)>,
        starving: Vec<String>,
        starving_for: Duration,
        /// Models to set aside, and for how long at least.
        aside: Vec<(String, Duration)>,
    },
    Reconcile {
        holdings: Vec<PoolHoldings>,
        sole: bool,
    },
    Seed {
        pool: String,
        config: OrderConfig,
        seed: OrderSeed,
    },
}

impl OrderCall {
    /// The requests that ended, as the call says.
    pub fn ended(&self) -> &[OrderRelease] {
        match self {
            OrderCall::Release(r) => std::slice::from_ref(r),
            OrderCall::Exchange(all) => &all.ended,
            _ => &[],
        }
    }

    /// Those who came.
    pub fn arrived(&self) -> Vec<&OrderWaiter> {
        match self {
            OrderCall::Arrive { waiters, .. } => waiters.iter().collect(),
            OrderCall::Exchange(all) => all.arrived.iter().flat_map(|a| &a.waiters).collect(),
            _ => Vec::new(),
        }
    }

    /// Those whose callers have gone.
    pub fn gone(&self) -> &[u64] {
        match self {
            OrderCall::Leave(ids) => ids,
            OrderCall::Exchange(all) => &all.gone,
            _ => &[],
        }
    }
}

/// The most requests one call of the order may name: Redis does nothing else
/// while it runs.
pub const ORDER_BATCH: usize = 16;

/// Why a call of the order has no answer. Either way it may have been
/// applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderError {
    /// The backend was not reached, did not answer in time or refuses to
    /// work at the moment.
    Backend(String),
    /// It ran the call and failed at it: a fault of the order itself, which
    /// trying again does not mend.
    Script(String),
}

impl std::fmt::Display for OrderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OrderError::Backend(e) | OrderError::Script(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for OrderError {}

/// A boxed, sendable future returned by the calls of the order.
pub type OrderFuture<T> = Pin<Box<dyn Future<Output = Result<T, OrderError>> + Send + 'static>>;

/// Tenants and keys the order is asked for in one call, together. Redis does
/// nothing else meanwhile.
const USAGE_IDS: usize = 100;

/// Ask for tenants and keys of one pool some at a time, one call after the
/// other, so that Redis has time for others between.
pub(crate) async fn in_parts<E, F: Future<Output = Result<OrderUsage, E>>>(
    mut tenants: Vec<Uuid>,
    mut keys: Vec<Uuid>,
    ask: impl Fn(Vec<Uuid>, Vec<Uuid>) -> F,
) -> Result<OrderUsage, E> {
    let mut all: Option<OrderUsage> = None;
    loop {
        let rest = tenants.split_off(tenants.len().min(USAGE_IDS));
        let rest_keys = keys.split_off(keys.len().min(USAGE_IDS - tenants.len()));
        let more = ask(tenants, keys).await?;
        let known = match all.take() {
            Some(mut known) => {
                known.add(more);
                known
            }
            None => more,
        };
        if rest.is_empty() && rest_keys.is_empty() {
            return Ok(known);
        }
        (all, tenants, keys) = (Some(known), rest, rest_keys);
    }
}

/// Cluster-wide slot accounting, one handle per replica.
///
/// Implementations must make [`SharedSlots::acquire`] atomic across every
/// limit in the claim (check all, then take all or nothing) and must record
/// holdings per replica, so a dead replica's holdings can be reclaimed and a
/// release never frees a slot its replica does not hold.
pub trait SharedSlots: Send + Sync + 'static {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)>;
    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts>;
    /// A session's step finished in a slot this replica holds: note when, and
    /// if the step chained onto the session's previous one (see
    /// [`SlotHold::arrived_ago`]) keep the slot for `hold.ttl` under
    /// `hold.id` instead of giving it back. A held slot leaves this replica's
    /// holdings but still counts against the pool, the ceiling, the tenant
    /// and the key; the first claim naming the id takes it over
    /// ([`AcquireOutcome::Redeemed`]), and one nobody takes is freed when it
    /// runs out. A step that did not chain, or a pool with `max_held` slots
    /// held already, or an id held already, has the slot released as by
    /// [`SharedSlots::release`]. Returns whether it is held.
    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)>;
    /// Replace everything this replica is recorded as holding with
    /// `holdings`.
    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome>;
    /// Cluster-wide occupancy: every pool together, then each of `pools`.
    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)>;
    /// Record `view` as this replica's scheduler state, replacing the last
    /// one; it expires after `ttl` unless published again.
    fn publish_view(&self, view: ReplicaView, ttl: Duration) -> SlotFuture<()>;
    /// The views every other live replica last published, and how many
    /// replicas are live. A replica that is no longer live is left out even
    /// while its view has not expired.
    fn peer_views(&self) -> SlotFuture<PeerViews>;
    /// Call the cluster's order. An implementation must never send a call a
    /// second time by itself: a release applied twice frees somebody else's
    /// slot.
    fn order(&self, by: OrderBy, call: OrderCall) -> OrderFuture<OrderAnswer>;
    /// What the order of `pool` knows of these tenants and keys, a thousand
    /// together at most. Changes nothing.
    fn order_usage(
        &self,
        algorithm: FairshareAlgorithm,
        pool: String,
        tenants: Vec<Uuid>,
        keys: Vec<Uuid>,
    ) -> OrderFuture<OrderUsage>;
}

/// Tuning for shared slots. [`Default`] is what the gateway runs with, apart
/// from `reconcile_interval` and `split_on_fallback`, which follow its
/// configuration.
#[derive(Debug, Clone)]
pub struct SharedSlotsConfig {
    /// How often this replica re-asserts its holdings.
    pub reconcile_interval: Duration,
    /// How often a replica in fallback mode tries to reconcile its way back.
    pub recovery_interval: Duration,
    /// A pool refused a slot retries after a random delay in this range even
    /// without a wakeup, so correctness never depends on one arriving.
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// Upper bound on any one backend call, on top of the backend's own
    /// timeouts. A call past it counts as a failure.
    pub op_timeout: Duration,
    /// Claims one pool may have outstanding at once. After a refusal the pool
    /// sends one at a time until a claim succeeds.
    pub max_pending_per_pool: usize,
    /// Calls of the cluster's order this replica has under way at once; what
    /// there is to say meanwhile goes together with the next one.
    pub order_calls: usize,
    /// In fallback mode, divide the limits across the live replicas (the
    /// split); otherwise each replica enforces them in full.
    pub split_on_fallback: bool,
    /// How often this replica publishes its [`ReplicaView`] while more than
    /// one replica is live. Each view lives for [`Self::view_ttl`].
    pub view_interval: Duration,
    /// Let the cluster's order decide who goes next, once every live replica
    /// does (see [`FairShare::set_fleet`]). Off: each replica decides among
    /// its own.
    pub shared_order: bool,
    /// How long a replica whose calls of the order keep failing in the order
    /// itself stays out of it; longer each time. A model whose requests are
    /// more than the backend can keep in order is looked at after a sixth of
    /// that, and comes back after the whole of it at the latest; that too is
    /// longer each time.
    pub order_rest: Duration,
    /// Leave models out of the order for a while whose requests are so short
    /// and so many that slots stand empty for its calls. Off only to try the
    /// order itself.
    pub order_yields: bool,
}

impl SharedSlotsConfig {
    /// How long a published view lives: three intervals, the heartbeat's
    /// own ratio, so one slow publish does not drop a replica from the view.
    pub fn view_ttl(&self) -> Duration {
        self.view_interval.max(Duration::from_millis(100)) * 3
    }
}

impl Default for SharedSlotsConfig {
    fn default() -> Self {
        SharedSlotsConfig {
            reconcile_interval: Duration::from_secs(5),
            recovery_interval: Duration::from_secs(1),
            retry_min: Duration::from_millis(100),
            retry_max: Duration::from_millis(250),
            op_timeout: Duration::from_secs(1),
            max_pending_per_pool: 8,
            order_calls: 2,
            split_on_fallback: true,
            view_interval: Duration::from_millis(500),
            shared_order: false,
            order_rest: Duration::from_secs(60),
            order_yields: true,
        }
    }
}

/// How this replica is enforcing the configured limits right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotMode {
    /// Limits enforced in full by this replica alone: one live replica, or
    /// both shared slots and the split turned off.
    Local,
    /// Each replica enforces `ceil(configured / replicas)`: shared slots are
    /// turned off and replica-aware sizing is on.
    Split,
    /// Limits are cluster-wide slots in the shared backend.
    Shared,
    /// Shared slots are on but unavailable; the split (or full per-replica
    /// limits, with the split off) applies until the backend answers again.
    Fallback,
}

impl SlotMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SlotMode::Local => "local",
            SlotMode::Split => "split",
            SlotMode::Shared => "shared",
            SlotMode::Fallback => "fallback",
        }
    }

    pub const ALL: [SlotMode; 4] = [
        SlotMode::Local,
        SlotMode::Split,
        SlotMode::Shared,
        SlotMode::Fallback,
    ];

    pub(crate) fn to_u8(self) -> u8 {
        match self {
            SlotMode::Local => 0,
            SlotMode::Split => 1,
            SlotMode::Shared => 2,
            SlotMode::Fallback => 3,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => SlotMode::Split,
            2 => SlotMode::Shared,
            3 => SlotMode::Fallback,
            _ => SlotMode::Local,
        }
    }
}

// ---------------------------------------------------------------------------
// In-process backend
// ---------------------------------------------------------------------------

pub(crate) fn pool_field(pool: &str) -> String {
    format!("p|{pool}")
}
pub(crate) fn tenant_field(pool: &str, tenant: &Uuid) -> String {
    format!("t|{pool}|{tenant}")
}
pub(crate) fn key_field(pool: &str, key: &Uuid) -> String {
    format!("k|{pool}|{key}")
}
pub(crate) fn held_field(pool: &str) -> String {
    format!("h|{pool}")
}
/// A background pool's requests: each runs as one sequence on the model's
/// servers, whatever slots its prompt takes in the pool.
pub(crate) fn requests_field(pool: &str) -> String {
    format!("n|{pool}")
}
pub(crate) const GLOBAL_FIELD: &str = "g";

/// The holdings owner a held slot is recorded under, beside the replicas.
pub(crate) fn hold_owner(id: &str) -> String {
    format!("hold:{id}")
}

/// A published view, with when it was published and how long it lives.
struct MemView {
    view: ReplicaView,
    at: Instant,
    ttl: Duration,
}

#[derive(Default)]
struct MemState {
    /// The cluster's order. Its counts are the ones claims are checked
    /// against too, as in Redis.
    order: ClusterOrder,
    live: HashSet<String>,
    /// When each session's step last finished, by hold id.
    recent: HashMap<String, Instant>,
    /// Holds in a row while the pool was waited on, by hold id.
    chain: HashMap<String, u32>,
    /// Until when someone waits for each pool, by pool id ("" for the
    /// global ceiling), as the Redis wait markers.
    waiting: HashMap<String, Instant>,
    /// The slots of the last background request refused in each pool.
    waiting_slots: HashMap<String, usize>,
    /// Until when a request for each pool has waited too long for slots to
    /// be held there, by pool id.
    starving: HashMap<String, Instant>,
    views: HashMap<String, MemView>,
    subscribers: Vec<Woken>,
    /// The replicas that take part in the order, by instance.
    members: HashMap<String, (Poke, FairshareAlgorithm)>,
    failing: bool,
}

/// Tells a replica that a slot is on offer to it.
type Poke = Arc<dyn Fn(u64) + Send + Sync>;

/// Tells a replica that a slot of this pool, or of any, came free.
type Woken = Arc<dyn Fn(Option<&str>) + Send + Sync>;

impl MemState {
    /// Who has an offer to collect, and its number.
    fn poked(&mut self) -> Vec<(Poke, u64)> {
        let pokes = self.order.take_pokes().into_iter();
        pokes
            .filter_map(|(instance, turn)| Some((self.members.get(&instance)?.0.clone(), turn)))
            .collect()
    }

    fn add(&mut self, instance: &str, field: &str, n: isize) {
        self.order.counts.add(instance, field, n);
        self.order.changed_outside(field);
    }

    fn count(&self, field: &str) -> usize {
        self.order.counts.total(field)
    }

    fn held(&self, instance: &str, field: &str) -> usize {
        self.order.counts.held(instance, field)
    }

    /// Free the holds that ran out; returns the pools freed in.
    fn purge_holds(&mut self) -> Vec<String> {
        let expired = self.order.expired_holds(cluster_ms());
        let mut freed = Vec::new();
        for id in expired {
            self.order.holds.remove(&id);
            freed.extend(self.reclaim(&hold_owner(&id)));
        }
        freed
    }

    /// Free every slot held in `pool` but `keep`; returns the pools freed in.
    fn free_pool_holds(&mut self, pool: &str, keep: Option<&str>) -> Vec<String> {
        let lead = format!("{pool}|");
        let ids: Vec<String> = self
            .order
            .holds
            .keys()
            .filter(|id| id.starts_with(&lead) && Some(id.as_str()) != keep)
            .cloned()
            .collect();
        let mut freed = Vec::new();
        for id in ids {
            self.order.holds.remove(&id);
            freed.extend(self.reclaim(&hold_owner(&id)));
        }
        freed
    }

    /// Move everything `from` holds to `to`, apart from the held-slot count,
    /// which is dropped.
    fn take_over(&mut self, from: &str, to: &str) {
        self.order.counts.take_over(from, to);
    }

    /// Free everything `instance` holds; the pools freed in.
    fn reclaim(&mut self, instance: &str) -> Vec<String> {
        let freed = self.order.counts.reclaim(instance);
        for (field, _) in &freed {
            self.order.changed_outside(field);
        }
        let pools = freed.iter().filter_map(|(f, _)| f.strip_prefix("p|"));
        pools.map(str::to_string).collect()
    }
}

/// Call counts of an [`InMemorySlots`] cluster, for tests.
#[derive(Debug, Default)]
pub struct SlotCalls {
    pub acquire: AtomicUsize,
    pub release: AtomicUsize,
    pub reconcile: AtomicUsize,
    pub publish_view: AtomicUsize,
    /// Calls of the order, whatever they ask.
    pub order: AtomicUsize,
}

/// An in-process cluster of [`InMemorySlots`] handles with the same
/// semantics as the Redis backend: atomic multi-limit claims, per-replica
/// holdings, reclaim of a replica taken down with [`InMemoryCluster::kill`],
/// and wakeups on release. For tests, and for running several schedulers in
/// one process.
#[derive(Clone, Default)]
pub struct InMemoryCluster {
    state: Arc<Mutex<MemState>>,
    calls: Arc<SlotCalls>,
}

impl InMemoryCluster {
    pub fn new() -> Self {
        Self::default()
    }

    /// A live replica's handle.
    pub fn gateway(&self, instance: &str) -> InMemorySlots {
        self.state.lock().unwrap().live.insert(instance.to_string());
        InMemorySlots {
            cluster: self.clone(),
            instance: instance.to_string(),
        }
    }

    /// Deliver release wakeups to `fairshare`.
    pub fn subscribe(&self, fairshare: &FairShare) {
        let fairshare = fairshare.clone();
        self.subscribe_with(move |pool| match pool {
            Some(pool) => fairshare.wake(pool),
            None => fairshare.wake_all(),
        });
    }

    /// [`InMemoryCluster::subscribe`] with `woken` to tell it of the pool
    /// where a slot came free, or of all of them.
    pub fn subscribe_with(&self, woken: impl Fn(Option<&str>) + Send + Sync + 'static) {
        let mut s = self.state.lock().unwrap();
        s.subscribers.push(Arc::new(woken));
    }

    /// `instance` takes part in the cluster's order from now on, and
    /// `fairshare` is told when a slot is on offer to it: what its heartbeat
    /// and its subscription do with Redis. Its heartbeat never expires;
    /// [`InMemoryCluster::kill`] stands for that.
    pub fn join_order(&self, instance: &str, algorithm: FairshareAlgorithm, fairshare: &FairShare) {
        fairshare.set_poke_listening(true);
        let fairshare = fairshare.clone();
        self.join_order_with(instance, algorithm, move |turn| {
            fairshare.poke_for(Some(turn))
        });
    }

    /// [`InMemoryCluster::join_order`] with `poke` to tell it of the offer of
    /// that number.
    pub fn join_order_with(
        &self,
        instance: &str,
        algorithm: FairshareAlgorithm,
        poke: impl Fn(u64) + Send + Sync + 'static,
    ) {
        let mut s = self.state.lock().unwrap();
        s.order.set_listening(instance, true);
        let member: (Poke, _) = (Arc::new(poke), algorithm);
        s.members.insert(instance.to_string(), member);
        drop(s);
        self.beat(instance);
    }

    /// The heartbeat of a replica that takes part in the order.
    fn beat(&self, instance: &str) {
        let mut s = self.state.lock().unwrap();
        let Some(algorithm) = s.members.get(instance).map(|m| m.1) else {
            return;
        };
        let now = cluster_ms();
        s.order.heartbeat(instance, algorithm, now, now);
        let poked = s.poked();
        drop(s);
        poked.iter().for_each(|(poke, turn)| poke(*turn));
    }

    /// The heartbeat of an `instance` that takes part in the order no more
    /// and stays live; [`InMemoryCluster::revive`] takes it back.
    pub fn step_out(&self, instance: &str) {
        let mut s = self.state.lock().unwrap();
        s.order.step_out(instance);
        let now = cluster_ms();
        s.order.old_heartbeat(instance, now, now);
    }

    /// Make every call fail (a backend outage) or succeed again.
    pub fn set_failing(&self, failing: bool) {
        self.state.lock().unwrap().failing = failing;
    }

    /// The backend loses everything it knows, and its replicas beat again
    /// next: a restart of Redis without its data.
    pub fn forget(&self) {
        let members: Vec<String> = {
            let mut s = self.state.lock().unwrap();
            s.order = ClusterOrder::default();
            let members: Vec<String> = s.members.keys().cloned().collect();
            for instance in &members {
                s.order.set_listening(instance, true);
            }
            members
        };
        members.iter().for_each(|instance| self.beat(instance));
    }

    /// A replica's heartbeat expiring: it stops being live and everything it
    /// held is reclaimed.
    pub fn kill(&self, instance: &str) {
        let (freed, subs) = {
            let mut s = self.state.lock().unwrap();
            s.live.remove(instance);
            if let Some(algorithm) = s.members.get(instance).map(|m| m.1) {
                s.order.set_listening(instance, false);
                s.order.deregister(instance, algorithm, cluster_ms());
                let (poked, subs) = (s.poked(), s.subscribers.clone());
                drop(s);
                subs.iter().for_each(|woken| woken(None));
                return poked.iter().for_each(|(poke, turn)| poke(*turn));
            }
            (s.reclaim(instance), s.subscribers.clone())
        };
        for pool in freed {
            for woken in &subs {
                woken(Some(&pool));
            }
        }
    }

    /// Mark a replica live again (a heartbeat after an expiry).
    pub fn revive(&self, instance: &str) {
        let mut s = self.state.lock().unwrap();
        s.live.insert(instance.to_string());
        if s.members.contains_key(instance) {
            s.order.set_listening(instance, true);
            drop(s);
            self.beat(instance);
        }
    }

    /// Cluster-wide occupancy of a pool.
    pub fn pool_in_flight(&self, pool: &str) -> usize {
        self.state.lock().unwrap().count(&pool_field(pool))
    }

    /// Cluster-wide requests a background pool runs, whatever slots they
    /// hold.
    pub fn background_requests(&self, pool: &str) -> usize {
        self.state.lock().unwrap().count(&requests_field(pool))
    }

    /// Cluster-wide occupancy of every pool together.
    pub fn global_in_flight(&self) -> usize {
        self.state.lock().unwrap().count(GLOBAL_FIELD)
    }

    /// Slots held for sessions' next steps in a pool.
    pub fn held_slots(&self, pool: &str) -> usize {
        self.state.lock().unwrap().count(&held_field(pool))
    }

    /// Free the holds that ran out now, as any backend call would.
    pub fn purge_holds(&self) {
        let (freed, subs) = {
            let mut s = self.state.lock().unwrap();
            (s.purge_holds(), s.subscribers.clone())
        };
        wake_all(&subs, freed);
    }

    /// What `instance` is recorded as holding in a pool.
    pub fn held(&self, instance: &str, pool: &str) -> usize {
        let s = self.state.lock().unwrap();
        s.held(instance, &pool_field(pool))
    }

    /// Record `n` extra slots for `instance` in a pool without a request
    /// behind them: the drift a lost release leaves.
    pub fn inject_drift(&self, instance: &str, pool: &str, n: usize) {
        let mut s = self.state.lock().unwrap();
        s.add(instance, &pool_field(pool), n as isize);
        s.add(instance, GLOBAL_FIELD, n as isize);
    }

    /// The cluster's order, for a call of one of its scripts.
    pub fn with_order<T>(&self, call: impl FnOnce(&mut ClusterOrder) -> T) -> T {
        call(&mut self.state.lock().unwrap().order)
    }

    pub fn calls(&self) -> &SlotCalls {
        &self.calls
    }

    /// The view `instance` last published, if it has not expired.
    pub fn view(&self, instance: &str) -> Option<ReplicaView> {
        let s = self.state.lock().unwrap();
        s.views
            .get(instance)
            .filter(|v| v.at.elapsed() < v.ttl)
            .map(|v| v.view.clone())
    }

    /// Record a view for `instance` as if it had published it, e.g. for a
    /// replica that is not running a scheduler in the test.
    pub fn put_view(&self, instance: &str, view: ReplicaView, ttl: Duration) {
        self.state.lock().unwrap().views.insert(
            instance.to_string(),
            MemView {
                view,
                at: Instant::now(),
                ttl,
            },
        );
    }
}

fn wake_all(subscribers: &[Woken], pools: Vec<String>) {
    for pool in pools {
        for woken in subscribers {
            woken(Some(&pool));
        }
    }
}

/// The cluster's time.
fn cluster_ms() -> u64 {
    if cfg!(test) {
        return crate::unix_ms();
    }
    static BEGAN: OnceLock<(Instant, u64)> = OnceLock::new();
    let (began, ms) = BEGAN.get_or_init(|| (Instant::now(), crate::unix_ms()));
    ms + began.elapsed().as_millis() as u64
}

/// One replica's handle on an [`InMemoryCluster`].
#[derive(Clone)]
pub struct InMemorySlots {
    cluster: InMemoryCluster,
    instance: String,
}

impl InMemorySlots {
    fn fail<T: Send + 'static>(&self) -> Option<SlotFuture<T>> {
        if self.cluster.state.lock().unwrap().failing {
            Some(Box::pin(async {
                Err(SlotError("backend unavailable".into()))
            }))
        } else {
            None
        }
    }
}

impl SharedSlots for InMemorySlots {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)> {
        self.cluster.calls.acquire.fetch_add(1, Ordering::Relaxed);
        if let Some(f) = self.fail() {
            return f;
        }
        let mut s = self.cluster.state.lock().unwrap();
        let pf = pool_field(&claim.pool);
        let tf = tenant_field(&claim.pool, &claim.tenant);
        let kf = key_field(&claim.pool, &claim.key);
        let counts = |s: &MemState| ClusterCounts {
            pool: s.count(&pf),
            global: s.count(GLOBAL_FIELD),
        };
        let live = s.live.contains(&self.instance);
        let mut freed = if live { s.purge_holds() } else { Vec::new() };
        if live && claim.starving {
            s.starving
                .insert(claim.pool.clone(), Instant::now() + WAIT_MARK);
            freed.extend(s.free_pool_holds(&claim.pool, claim.hold.as_deref()));
        }
        let held = claim
            .hold
            .as_ref()
            .filter(|id| s.order.holds.contains_key(*id));
        // Background work steps aside while an interactive request waits on
        // its model or on the ceiling anywhere, as the Redis backend does.
        let now = Instant::now();
        let marked = |s: &MemState, mark: &str| s.waiting.get(mark).is_some_and(|t| *t > now);
        // Background work under its floor does not step aside, and an
        // interactive claim leaves one request free while its background
        // pool waits with a request that fits within its floor, so
        // background work on a full model still moves. The model's room
        // counts requests, as its servers run them, not a background
        // request's slots.
        let slots = claim.slots.max(1);
        let own = s.count(&pf);
        let requests = |s: &MemState, pool: &str| match s.count(&requests_field(pool)) {
            0 => s.count(&pool_field(pool)),
            n => n,
        };
        let own_requests = requests(&s, &claim.pool);
        let (sib, sib_requests) = claim
            .sibling
            .as_deref()
            .map_or((0, 0), |sib| (s.count(&pool_field(sib)), requests(&s, sib)));
        let under_floor = claim.background
            && own + slots <= claim.floor
            && own_requests + sib_requests < claim.model_cap;
        let yield_to_interactive = claim.background
            && !under_floor
            && (claim.sibling.as_deref().is_some_and(|sib| marked(&s, sib)) || marked(&s, ""));
        let background_next = claim
            .sibling
            .as_deref()
            .filter(|sib| marked(&s, sib))
            .map(|sib| s.waiting_slots.get(sib).copied().unwrap_or(1));
        let reserved = match background_next {
            Some(next) if !claim.background && sib + next <= claim.floor => sib_requests + 1,
            _ => sib_requests,
        };
        let used = own + reserved;
        let fits =
            under_floor || used + slots <= claim.pool_cap || (own == 0 && used < claim.pool_cap);
        let outcome = if !live {
            AcquireOutcome::NotRegistered
        } else if let Some(id) = held {
            s.order.holds.remove(id);
            s.take_over(&hold_owner(id), &self.instance);
            AcquireOutcome::Redeemed
        } else if claim.redeem_only {
            AcquireOutcome::NotHeld
        } else if yield_to_interactive || !fits {
            AcquireOutcome::Denied(SlotDenial::Pool)
        } else if s.count(GLOBAL_FIELD) >= claim.global_cap {
            AcquireOutcome::Denied(SlotDenial::Global)
        } else if claim.tenant_cap.is_some_and(|c| s.count(&tf) >= c) {
            AcquireOutcome::Denied(SlotDenial::Tenant)
        } else if claim.key_cap.is_some_and(|c| s.count(&kf) >= c) {
            AcquireOutcome::Denied(SlotDenial::Key)
        } else {
            for f in [GLOBAL_FIELD, &tf, &kf] {
                s.add(&self.instance, f, 1);
            }
            if claim.background {
                s.add(&self.instance, &requests_field(&claim.pool), 1);
            }
            s.add(&self.instance, &pf, slots as isize);
            if !claim.background {
                s.order.claims_passed = 0;
            }
            AcquireOutcome::Granted
        };
        if let AcquireOutcome::Denied(denial) = outcome {
            let mark = match denial {
                SlotDenial::Global if !claim.background => String::new(),
                _ => claim.pool.clone(),
            };
            if mark.is_empty() {
                s.order.claims_wait = cluster_ms() + CLAIM_WAITS_MS;
            }
            s.waiting.insert(mark, Instant::now() + WAIT_MARK);
            if claim.background {
                s.waiting_slots.insert(claim.pool.clone(), slots);
            }
        }
        let c = counts(&s);
        let subs = s.subscribers.clone();
        drop(s);
        wake_all(&subs, freed);
        Box::pin(async move { Ok((outcome, c)) })
    }

    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)> {
        let mut s = self.cluster.state.lock().unwrap();
        let freed = s.purge_holds();
        let now = Instant::now();
        s.recent
            .retain(|_, done| now.saturating_duration_since(*done) < hold.remember);
        let MemState { recent, chain, .. } = &mut *s;
        chain.retain(|id, _| recent.contains_key(id));
        let arrived = now.checked_sub(hold.arrived_ago).unwrap_or(now);
        let chained = s
            .recent
            .insert(hold.id.clone(), now)
            .is_some_and(|done| arrived.saturating_duration_since(done) <= hold.ttl);
        let pf = pool_field(&slot.pool);
        let hf = held_field(&slot.pool);
        let mine = |s: &MemState, f: &str| s.held(&self.instance, f);
        let waited = [slot.pool.as_str(), ""]
            .iter()
            .any(|p| s.waiting.get(*p).is_some_and(|until| *until > now));
        let run = s.chain.get(&hold.id).copied().unwrap_or(0);
        let starving = s.starving.get(&slot.pool).is_some_and(|until| *until > now);
        let can = slot.slots <= 1
            && chained
            && !starving
            && (!waited || run < hold.max_run)
            && s.count(&hf) < hold.max_held
            && !s.order.holds.contains_key(&hold.id)
            && mine(&s, &pf) > 0;
        if !can {
            s.chain.remove(&hold.id);
            drop(s);
            wake_all(
                &self.cluster.state.lock().unwrap().subscribers.clone(),
                freed,
            );
            let release = self.release(slot);
            return Box::pin(async move { release.await.map(|c| (false, c)) });
        }
        let owner = hold_owner(&hold.id);
        for f in [
            GLOBAL_FIELD.to_string(),
            pf.clone(),
            tenant_field(&slot.pool, &slot.tenant),
            key_field(&slot.pool, &slot.key),
            requests_field(&slot.pool),
        ] {
            if mine(&s, &f) > 0 {
                s.add(&self.instance, &f, -1);
                s.add(&owner, &f, 1);
            }
        }
        s.add(&owner, &hf, 1);
        if waited {
            s.chain.insert(hold.id.clone(), run + 1);
        } else {
            s.chain.remove(&hold.id);
        }
        let until = cluster_ms() + hold.ttl.as_millis().max(1) as u64;
        s.order.holds.insert(hold.id, until);
        let counts = ClusterCounts {
            pool: s.count(&pf),
            global: s.count(GLOBAL_FIELD),
        };
        let subs = s.subscribers.clone();
        drop(s);
        wake_all(&subs, freed);
        Box::pin(async move { Ok((true, counts)) })
    }

    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts> {
        self.cluster.calls.release.fetch_add(1, Ordering::Relaxed);
        if let Some(f) = self.fail() {
            return f;
        }
        let pf = pool_field(&slot.pool);
        let (counts, subs) = {
            let mut s = self.cluster.state.lock().unwrap();
            for f in [
                GLOBAL_FIELD.to_string(),
                pf.clone(),
                tenant_field(&slot.pool, &slot.tenant),
                key_field(&slot.pool, &slot.key),
                requests_field(&slot.pool),
            ] {
                let held = s.held(&self.instance, &f);
                let n = if f == pf { slot.slots.max(1) } else { 1 };
                if held > 0 {
                    s.add(&self.instance, &f, -(n.min(held) as isize));
                }
            }
            (
                ClusterCounts {
                    pool: s.count(&pf),
                    global: s.count(GLOBAL_FIELD),
                },
                s.subscribers.clone(),
            )
        };
        for woken in subs {
            woken(Some(&slot.pool));
            if let Some(sibling) = &slot.sibling {
                woken(Some(sibling));
            }
        }
        Box::pin(async move { Ok(counts) })
    }

    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome> {
        self.cluster.calls.reconcile.fetch_add(1, Ordering::Relaxed);
        if let Some(f) = self.fail() {
            return f;
        }
        let (freed, subs) = {
            let mut s = self.cluster.state.lock().unwrap();
            if !s.live.contains(&self.instance) {
                return Box::pin(async { Ok(ReconcileOutcome::NotRegistered) });
            }
            let freed = s.reclaim(&self.instance);
            for h in &holdings {
                s.add(&self.instance, &pool_field(&h.pool), h.slots as isize);
                s.add(&self.instance, GLOBAL_FIELD, h.in_flight as isize);
                if h.is_background() {
                    s.add(
                        &self.instance,
                        &requests_field(&h.pool),
                        h.in_flight as isize,
                    );
                }
                for (t, n) in &h.tenants {
                    s.add(&self.instance, &tenant_field(&h.pool, t), *n as isize);
                }
                for (k, n) in &h.keys {
                    s.add(&self.instance, &key_field(&h.pool, k), *n as isize);
                }
            }
            (freed, s.subscribers.clone())
        };
        for pool in freed {
            for woken in &subs {
                woken(Some(&pool));
            }
        }
        Box::pin(async { Ok(ReconcileOutcome::Synced) })
    }

    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)> {
        if let Some(f) = self.fail() {
            return f;
        }
        let s = self.cluster.state.lock().unwrap();
        let global = s.count(GLOBAL_FIELD);
        let per = pools.iter().map(|p| s.count(&pool_field(p))).collect();
        Box::pin(async move { Ok((global, per)) })
    }

    fn publish_view(&self, view: ReplicaView, ttl: Duration) -> SlotFuture<()> {
        self.cluster
            .calls
            .publish_view
            .fetch_add(1, Ordering::Relaxed);
        if let Some(f) = self.fail() {
            return f;
        }
        self.cluster.put_view(&self.instance, view, ttl);
        Box::pin(async { Ok(()) })
    }

    fn peer_views(&self) -> SlotFuture<PeerViews> {
        if let Some(f) = self.fail() {
            return f;
        }
        let s = self.cluster.state.lock().unwrap();
        let mut views: Vec<PeerView> = s
            .live
            .iter()
            .filter(|instance| **instance != self.instance)
            .filter_map(|instance| {
                let v = s.views.get(instance)?;
                let age = v.at.elapsed();
                (age < v.ttl).then(|| PeerView {
                    instance: instance.clone(),
                    view: v.view.clone(),
                    age_ms: age.as_millis() as u64,
                })
            })
            .collect();
        views.sort_by(|a, b| a.instance.cmp(&b.instance));
        let peers = PeerViews {
            live: s.live.len(),
            views,
        };
        Box::pin(async move { Ok(peers) })
    }

    fn order(&self, by: OrderBy, call: OrderCall) -> OrderFuture<OrderAnswer> {
        self.cluster.calls.order.fetch_add(1, Ordering::Relaxed);
        let mut s = self.cluster.state.lock().unwrap();
        if s.failing {
            let down = OrderError::Backend("backend unavailable".into());
            return Box::pin(async { Err(down) });
        }
        let by = OrderCaller {
            gateway: self.instance.clone(),
            algorithm: by.algorithm,
            epoch: by.epoch,
        };
        let answer = s.order.call(&by, cluster_ms(), &call);
        let poked = s.poked();
        let freed = s.order.take_wake().into_iter().collect();
        let subs = s.subscribers.clone();
        drop(s);
        wake_all(&subs, freed);
        poked.iter().for_each(|(poke, turn)| poke(*turn));
        Box::pin(async move { Ok(answer) })
    }

    fn order_usage(
        &self,
        _algorithm: FairshareAlgorithm,
        pool: String,
        tenants: Vec<Uuid>,
        keys: Vec<Uuid>,
    ) -> OrderFuture<OrderUsage> {
        let s = self.cluster.state.lock().unwrap();
        if s.failing {
            let down = OrderError::Backend("backend unavailable".into());
            return Box::pin(async { Err(down) });
        }
        let usage = s.order.usage(cluster_ms(), &pool, &tenants, &keys);
        Box::pin(async move { Ok(usage) })
    }
}

impl ClusterOrder {
    fn call(&mut self, by: &OrderCaller, now: u64, call: &OrderCall) -> OrderAnswer {
        match call {
            OrderCall::Arrive {
                pool,
                config,
                waiters,
            } => self.arrive(by, now, pool, config, waiters),
            OrderCall::Release(r) => self.release(by, now, r),
            OrderCall::Leave(ids) => self.leave(by, now, ids),
            OrderCall::Exchange(all) => self.exchange(by, now, all),
            OrderCall::Poll {
                configs,
                starving,
                starving_for,
                aside,
            } => {
                let ms = |t: &Duration| t.as_millis() as u64;
                let aside: Vec<_> = aside.iter().map(|(m, t)| (m.clone(), ms(t))).collect();
                self.poll(by, now, configs, starving, ms(starving_for), &aside)
            }
            OrderCall::Reconcile { holdings, sole } => self.reconcile(by, now, holdings, *sole),
            OrderCall::Seed { pool, config, seed } => self.seed(by, now, pool, config, seed),
        }
    }
}
