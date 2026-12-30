//! One pool: its waiting requests, its slots, and the grants it hands out.
//! Who goes next, and what each is billed, is the pool's [`order`].

use super::*;
use crate::order::{Charged, Member, Place, PoolOrder};

mod line;
pub(crate) use line::{ClusterQueue, Given, Line, Run, Ticket};

pub(crate) struct Waiter {
    /// Its place in the pool's order.
    place: Place,
    pub(crate) cost: u32,
    /// The pool slots it asks for; once taken, the slots it holds (capped
    /// by [`Pool::slots_for`]).
    pub(crate) slots: usize,
    pub(crate) session: Option<String>,
    /// Session affinity put it ahead of an older request when it was taken.
    pub(crate) jumped: bool,
    /// Shared mode: a claim for only its session's held slot has been tried.
    probed: bool,
    /// Times a later request of its key was served first, through session
    /// affinity.
    passed: u32,
    pub(crate) enqueued: Instant,
    /// The local fast path would have admitted it on arrival; in shared mode
    /// it is still reported as fast if its first claim succeeds.
    pub(crate) fast: bool,
    /// What its slot was billed when it was taken, and whether the shared
    /// backend may yet refuse the slot.
    pub(crate) charged: Option<Charged>,
    claimed: bool,
    /// Its place in the cluster's line.
    ticket: Ticket,
    pub(crate) respond: oneshot::Sender<Admitted>,
}

/// Where a slot held for a session's next step is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldIn {
    /// In the pool: it stays taken here.
    Pool,
    /// In the shared backend, where any replica's claim can take it.
    Backend,
    /// Nowhere: the slot is given back.
    Nowhere,
}

/// What becomes of a finished step's slot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StepEnd {
    Release,
    /// Held in the pool for the session's next step.
    Held,
    /// To be held in the shared backend for the session's next step, if
    /// the step chained onto the one before.
    HoldInBackend {
        session: String,
        arrived: Instant,
    },
}

/// The id a slot held for `session` in `pool` goes by in the shared
/// backend, the same on every replica.
pub(crate) fn hold_id(pool: &PoolKey, session: &str) -> String {
    format!("{}|{session}", pool.slot_id())
}

/// Who a grant goes to, for [`Pool::send`].
pub(crate) struct Grant {
    tenant: Uuid,
    key: Uuid,
    session: Option<String>,
    /// It went ahead of an older request.
    jumped: bool,
    /// The pool slots it holds.
    slots: usize,
    /// What it was billed, to be settled when it ends.
    charged: Option<Charged>,
    /// What the cluster's order billed, if that gave the slot.
    given: Option<Given>,
}

impl Grant {
    pub(crate) fn new(tenant: Uuid, key: Uuid, session: Option<String>, jumped: bool) -> Self {
        Grant {
            tenant,
            key,
            session,
            jumped,
            slots: 1,
            charged: None,
            given: None,
        }
    }

    pub(crate) fn billed(mut self, charged: Option<Charged>) -> Self {
        self.charged = charged;
        self
    }

    pub(crate) fn holding(mut self, slots: usize) -> Self {
        self.slots = slots.max(1);
        self
    }
}

/// A waiter whose cluster-wide slot claim is outstanding. It already holds
/// its local slot, so local limits count it.
pub(crate) struct PendingClaim {
    pub(crate) tenant: Uuid,
    pub(crate) key: Uuid,
    pub(crate) waiter: Waiter,
}

/// A tenant's backlog, split per key so the key level can pick fairly.
#[derive(Default)]
pub(crate) struct TenantQueue {
    pub(crate) keys: HashMap<Uuid, VecDeque<Waiter>>,
    len: usize,
}

impl TenantQueue {
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Put a waiter in line, by age: a new one goes last, one whose claim was
    /// refused back to where it was.
    fn insert(&mut self, key: Uuid, waiter: Waiter) {
        let queue = self.keys.entry(key).or_default();
        let at = queue.partition_point(|w| w.place < waiter.place);
        queue.insert(at, waiter);
        self.len += 1;
    }

    fn pop_at(&mut self, key: &Uuid, at: usize) -> Option<Waiter> {
        let queue = self.keys.get_mut(key)?;
        let waiter = queue.remove(at)?;
        if queue.is_empty() {
            self.keys.remove(key);
        }
        self.len -= 1;
        Some(waiter)
    }
}

/// The next ledger's name (see [`Pool::new_order`]).
static NEXT_LEDGER: AtomicU64 = AtomicU64::new(1);

/// How much of the going rate each settled request keeps (see
/// [`Pool::settle`]): the rate follows roughly the last few hundred requests.
const SETTLE_DECAY: f64 = 0.995;

/// Finished requests before a pool's mean hold says anything ([`Pool::mean_hold`]).
const MIN_HOLDS: i32 = 5;

/// The mean of `n` holds of `ms` together, both decayed by [`SETTLE_DECAY`]
/// with each finish, so [`MIN_HOLDS`] of them count for a little less than
/// that many. `None` before there are as many.
fn mean_hold(ms: f64, n: f64) -> Option<Duration> {
    let enough = (1.0 - SETTLE_DECAY.powi(MIN_HOLDS)) / (1.0 - SETTLE_DECAY);
    (n >= enough - 1e-9).then(|| Duration::from_secs_f64(ms / n / 1000.0))
}

/// What a model's other pool holds, waits for and keeps (see
/// [`Pool::effective_with`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SiblingLoad {
    /// Slots its requests hold: its requests, or more in a background pool
    /// with long prompts.
    pub(crate) slots: usize,
    /// Requests it runs: each one sequence on the model's servers.
    pub(crate) requests: usize,
    pub(crate) queued: usize,
    /// Slots of the request it would admit next, if any waits.
    pub(crate) next: Option<usize>,
    /// Its floor here ([`Pool::floor_at`]).
    pub(crate) floor: usize,
}

/// One model's scheduling pool: the group → tenant → key share tree.
///
/// Keys are known by their id alone, not by (tenant, key): that relies on
/// `api_keys.id` being globally unique, which it is.
pub(crate) struct Pool {
    key: PoolKey,
    pub(crate) model: String,
    algorithm: FairshareAlgorithm,
    /// Slots enforced here: `replica_share(configured_cap, divisor)`.
    cap: usize,
    pub(crate) configured_cap: usize,
    /// What the configured limits are divided by: the live replica count in
    /// split mode, 1 otherwise.
    divisor: usize,
    /// Requests holding slots here (claims out with the backend included).
    pub(crate) in_flight: usize,
    /// The slots they hold: `in_flight`, or more in a background pool where
    /// a request with a long prompt holds several. Pool limits count these;
    /// tenant and key limits count requests.
    pub(crate) slots: usize,
    pub(crate) queued_total: usize,
    /// Who goes next, what each was billed, and what runs.
    pub(crate) order: PoolOrder,
    /// The waiting requests, each under the tenant that owns its key now.
    pub(crate) queues: HashMap<Uuid, TenantQueue>,
    /// Places in line are counted from here ([`Pool::next_place`]).
    opened: Instant,
    places: u64,
    /// Decayed sums of what finished requests were billed and how long they
    /// held their slots, in ms: the pool's going rate of cost per slot-ms,
    /// which [`Pool::settle`] bills actual slot time at.
    settled_cost: f64,
    settled_ms: f64,
    /// Decayed sums of how long finished requests held their place, in ms,
    /// and of how many finished: the mean hold ([`Pool::mean_hold`]), which
    /// says how often a place comes free while the pool is full.
    held_ms: f64,
    held_n: f64,
    /// When the pool last became idle (no permits, no waiters); `None` while
    /// it is in use.
    pub(crate) idle_since: Option<Instant>,
    /// Shared mode: claims outstanding with the backend, by id.
    pub(crate) pending: HashMap<u64, PendingClaim>,
    /// Shared mode: a claim was refused, so send one at a time until one
    /// succeeds.
    pub(crate) probing: bool,
    /// Shared mode: the pool is full cluster-wide; wait for a wakeup.
    pub(crate) blocked: bool,
    /// Shared mode: the pool's cluster-wide occupancy as last reported.
    pub(crate) cluster_in_flight: Option<usize>,
    /// Session affinity. Not cleared by [`Pool::reset`]: a session stays
    /// cached upstream while the pool is idle between its steps.
    pub(crate) affinity: affinity::Affinity,
    /// Where `affinity`'s setting comes from: the scheduler's, which
    /// [`FairShare::set_session_affinity`] changes, or the model's own.
    pub(crate) affinity_source: PoolAffinity,
    /// Background pools: the share of the model's pool and of the global
    /// ceiling this pool may fill (see [`background_cap`]).
    pub(crate) share: f64,
    /// Background pools: the model's interactive requests are waiting, so
    /// only the floor is open, and only to requests that fit in it whole
    /// (see [`Pool::fits`]).
    yielding: bool,
    /// Background pools: what the model's servers can still take, as last
    /// read from them (see [`ServerRoom`]). `None`: never read, so nothing
    /// is held back on their account.
    server_room: Option<ServerRoom>,
    /// The pool's side of the cluster's order.
    pub(crate) line: Line,
    ctl_tx: mpsc::UnboundedSender<Ctl>,
}

/// A background pool's view of its model's servers: the requests they can
/// still start, this replica's part of it, as of their last reading, less
/// what this pool has started since (see [`Pool::set_server_room`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServerRoom {
    /// Requests the servers can still start, this replica's part.
    pub(crate) left: usize,
    /// The servers had requests waiting in their own queues: a request that
    /// ends gives its place to one of those, not to new background work.
    pub(crate) queueing: bool,
}

impl Pool {
    pub(crate) fn new(
        key: PoolKey,
        algorithm: FairshareAlgorithm,
        cap: usize,
        ctl_tx: mpsc::UnboundedSender<Ctl>,
    ) -> Self {
        Pool {
            model: key.display_name().to_string(),
            key,
            algorithm,
            cap: cap.max(1),
            configured_cap: cap.max(1),
            divisor: 1,
            in_flight: 0,
            slots: 0,
            queued_total: 0,
            order: Self::new_order(algorithm, 1),
            queues: HashMap::new(),
            opened: Instant::now(),
            places: 0,
            settled_cost: 0.0,
            settled_ms: 0.0,
            held_ms: 0.0,
            held_n: 0.0,
            idle_since: None,
            pending: HashMap::new(),
            probing: false,
            blocked: false,
            cluster_in_flight: None,
            affinity: affinity::Affinity::default(),
            affinity_source: PoolAffinity::Scheduler,
            share: DEFAULT_BACKGROUND_SHARE,
            yielding: false,
            server_room: None,
            line: Line::default(),
            ctl_tx,
        }
    }

    /// An empty order. Its ledger is new, so no bill of an earlier one is
    /// ever settled in it.
    fn new_order(algorithm: FairshareAlgorithm, divisor: usize) -> PoolOrder {
        let ledger = NEXT_LEDGER.fetch_add(1, Ordering::Relaxed);
        PoolOrder::new(ledger, algorithm, divisor)
    }

    /// The place in line of a request that arrived at `enqueued`.
    fn next_place(&mut self, enqueued: Instant) -> Place {
        self.places += 1;
        let arrival = enqueued.saturating_duration_since(self.opened);
        Place {
            arrival: arrival.as_nanos() as u64,
            id: self.places,
        }
    }

    /// Set the configured pool size; the enforced cap follows from it.
    pub(crate) fn set_configured_cap(&mut self, configured: usize) {
        self.configured_cap = configured.max(1);
        self.cap = replica_share(self.configured_cap, self.divisor);
    }

    pub(crate) fn set_divisor(&mut self, divisor: usize) {
        self.divisor = divisor.max(1);
        self.cap = replica_share(self.configured_cap, self.divisor);
        self.order.set_divisor(self.divisor);
    }

    /// Forget every cluster-wide refusal: something may have been freed.
    pub(crate) fn unblock(&mut self) {
        self.blocked = false;
        self.order.unblock();
    }

    /// Record whose request `req` is, with its weights and caps, which hold
    /// for the requests already queued too. If its key was moved to another
    /// tenant, its queued requests move along.
    pub(crate) fn track_meta(&mut self, req: &AdmitRequest) {
        let moved_from = self.order.meta(&Member {
            group: &req.group,
            group_weight: req.group_weight,
            tenant: req.tenant,
            tenant_weight: req.weight,
            tenant_cap: req.tenant_max_in_flight.unwrap_or(0),
            key: req.key,
            key_weight: req.key_weight,
            key_cap: req.key_max_in_flight.unwrap_or(0),
            end_user: req.end_user.as_ref(),
        });
        let Some(from) = moved_from else {
            return;
        };
        let Some(queue) = self.queues.get_mut(&from) else {
            return;
        };
        let Some(waiters) = queue.keys.remove(&req.key) else {
            return;
        };
        queue.len -= waiters.len();
        if queue.is_empty() {
            self.queues.remove(&from);
        }
        let queue = self.queues.entry(req.tenant).or_default();
        queue.len += waiters.len();
        queue.keys.insert(req.key, waiters);
    }

    /// The tenant `key` belongs to now: the one its latest admission named.
    /// A request already running, or a session slot held, under the old
    /// tenant when the key moved is still billed there, but the key's
    /// queue is its owner's.
    fn key_owner(&self, key: &Uuid, fallback: Uuid) -> Uuid {
        self.order.keys.get(key).map_or(fallback, |k| k.tenant)
    }

    /// The number of slots this pool can actually fill right now: `cap` (the
    /// pool's cap as [`Pool::reported_caps`] gives it), or fewer when the
    /// global ceiling leaves less headroom than that. Group
    /// and tenant splits are taken from this figure, not from the pool cap,
    /// so a ceiling that binds below the pool still reserves every group's
    /// share of what is really available. Splitting the nominal cap instead
    /// hands the largest group a cap it can never reach, and it then never
    /// has to yield a freed slot to a smaller group.
    fn effective_cap(&self, cap: usize, headroom: usize) -> usize {
        cap.min(self.slots.saturating_add(headroom)).max(1)
    }

    /// The pool's size as views report it, `(cap, configured_cap)`. A
    /// background pool reports the share of the model's pool it may fill,
    /// which is what admission enforces (see [`Pool::claim`]), so its fair
    /// shares and bars are drawn against the slots background work can use
    /// rather than the whole model.
    pub(crate) fn reported_caps(&self) -> (usize, usize) {
        if self.key.is_background() {
            (
                background_cap(self.cap, self.share).max(1),
                background_cap(self.configured_cap, self.share).max(1),
            )
        } else {
            (self.cap, self.configured_cap)
        }
    }

    /// The slots this pool may fill now, given what the same model's other
    /// pool holds and has waiting (`sibling`), and the replica's in-flight
    /// total against its ceiling.
    ///
    /// The model's room counts requests, since its servers run each as one
    /// sequence: an interactive pool gives up one slot per request
    /// background work runs, whatever slots their prompts take in the
    /// background pool, and while background work waits with a request that
    /// fits within its floor ([`Pool::floor_at`]), one more for that
    /// request. A background pool takes nothing new while an interactive
    /// request waits, except up to its floor while the model has room for
    /// one more request, and fills at most its share of the pool and of the
    /// ceiling, both counting every request in flight; the rest stays free
    /// for interactive arrivals. See [`Pool::fits`] for a request of several
    /// slots.
    pub(crate) fn effective_with(
        &self,
        headroom: usize,
        sibling: &SiblingLoad,
        replica_in_flight: usize,
        ceiling: usize,
    ) -> usize {
        if !self.key.is_background() {
            let next_fits = sibling
                .next
                .is_some_and(|next| sibling.slots + next <= sibling.floor);
            let reserved = sibling.requests + usize::from(sibling.queued > 0 && next_fits);
            return self
                .cap
                .saturating_sub(reserved)
                .min(self.slots.saturating_add(headroom))
                .max(1);
        }
        let effective = if sibling.queued > 0 {
            let model_room = self.in_flight + sibling.requests < self.cap;
            if model_room {
                self.slots.max(self.floor_at(self.cap))
            } else {
                self.slots
            }
        } else {
            let pool_room = background_cap(self.cap, self.share).saturating_sub(sibling.slots);
            let global_room = background_cap(ceiling, self.share).saturating_sub(replica_in_flight);
            pool_room.min(self.slots.saturating_add(global_room))
        };
        // No more than the model's servers can start: work sent past that
        // waits in a server's own queue, where it cannot move to a server
        // that frees up and its time limit already runs.
        match self.server_room {
            Some(room) => effective.min(self.slots.saturating_add(room.left)),
            None => effective,
        }
    }

    /// Background pools: what the model's servers can still start, this
    /// replica's part, and whether they have requests queued, as just read
    /// from them; `None` when they could not be read, which holds nothing
    /// back. Replaces what is left of the last reading. An interactive pool
    /// ignores it.
    pub(crate) fn set_server_room(&mut self, room: Option<ServerRoom>) {
        if self.key.is_background() {
            self.server_room = room;
        }
    }

    /// The slots of the request this pool would admit next, were `room`
    /// slots free: what a background pool waits to fit within its floor.
    /// `None` with nothing queued.
    pub(crate) fn next_slots(&mut self, room: usize) -> Option<usize> {
        let (tenant, key) = self.order.peek(room)?;
        let queue = &self.queues[&tenant].keys[&key];
        let at = self.affinity.pick(
            queue
                .iter()
                .map(|w| (w.session.as_deref(), w.enqueued, w.passed)),
            Instant::now(),
        );
        Some(self.slots_for(queue[at].slots))
    }

    /// A background pool's floor in a model pool of `cap`
    /// ([`background_floor`]), never above its share, which a share too
    /// small for the floor, or of zero, keeps: an interactive pool reserves
    /// no slot its background pool could not fill. 0 for an interactive
    /// pool.
    pub(crate) fn floor_at(&self, cap: usize) -> usize {
        if !self.key.is_background() {
            return 0;
        }
        background_floor(cap).min(background_cap(cap, self.share))
    }

    /// This pool's floor here, in this replica's pool, and in the whole
    /// model's pool, for claims on the shared backend.
    pub(crate) fn floors(&self) -> (usize, usize) {
        (self.floor_at(self.cap), self.floor_at(self.configured_cap))
    }

    /// Note whether the model's interactive requests are waiting on this
    /// pool (see [`Pool::fits`]): only a background pool yields.
    pub(crate) fn set_yielding(&mut self, sibling_queued: usize) {
        self.yielding = self.key.is_background() && sibling_queued > 0;
    }

    /// The slots a request asking for `asked` holds here: one in an
    /// interactive pool; in a background pool what it asks, capped at the
    /// background share of the pool so it can still run.
    fn slots_for(&self, asked: usize) -> usize {
        if !self.key.is_background() {
            return 1;
        }
        asked.clamp(1, background_cap(self.cap, self.share).max(1))
    }

    /// Whether a request holding `slots` fits under `effective`: in the room
    /// left, or alone, with nothing else holding a slot here and some room,
    /// so a request as big as the whole share is not starved by smaller ones.
    /// Not alone while yielding: the room is then the floor kept from
    /// waiting interactive requests, and a request bigger than it waits
    /// for them, as it does in the shared backend.
    fn fits(&self, slots: usize, effective: usize) -> bool {
        self.slots.saturating_add(slots) <= effective
            || (self.slots == 0 && effective > 0 && !self.yielding)
    }

    pub(crate) fn can_grant_immediately(&self, req: &AdmitRequest, effective: usize) -> bool {
        if !self.fits(self.slots_for(req.slots), effective) || self.queued_total > 0 {
            return false;
        }
        if !self.order.tenant_has_room(&req.tenant) || !self.order.key_has_room(&req.key) {
            return false;
        }
        match self.algorithm {
            FairshareAlgorithm::Weighted => true,
            FairshareAlgorithm::Hierarchical => {
                let caps = self.order.group_caps(effective);
                let cap = caps.get(req.group.as_str()).copied();
                let group = self.order.groups.get(req.group.as_str());
                group.map_or(0, |g| g.running) < cap.unwrap_or(effective)
            }
        }
    }

    /// Take `slots` of the pool for one request.
    fn take_slots(&mut self, slots: usize) {
        self.in_flight += 1;
        self.slots += slots;
        if let Some(room) = self.server_room.as_mut() {
            room.left = room.left.saturating_sub(slots);
        }
    }

    /// Housekeeping: see [`PoolOrder::forget_quiet_tenants`].
    pub(crate) fn forget_quiet_tenants(&mut self) {
        self.order.forget_quiet_tenants();
    }

    fn make_admitted(
        &mut self,
        mut grant: Grant,
        admission: Admission,
        waited: Duration,
    ) -> Admitted {
        let run = self.begin_run(&mut grant);
        Admitted {
            permit: Permit {
                release: Some(self.ctl_tx.clone()),
                tenant: grant.tenant,
                key: grant.key,
                pool: self.key.clone(),
                session: grant.session,
                slots: grant.slots,
                granted: Instant::now(),
                charged: grant.charged,
                run,
                pardoned: Arc::new(AtomicBool::new(false)),
            },
            admission,
            waited,
        }
    }

    pub(crate) fn send(
        &mut self,
        grant: Grant,
        respond: oneshot::Sender<Admitted>,
        admission: Admission,
        waited: Duration,
    ) {
        let arrived = Instant::now()
            .checked_sub(waited)
            .unwrap_or_else(Instant::now);
        self.affinity
            .granted(grant.session.as_deref(), grant.jumped, arrived);
        // Only affinity's own reordering counts as passing. In shared mode
        // concurrent claims for one key can land out of order too; that is
        // not a request being passed over.
        if grant.jumped {
            self.pass_earlier(grant.tenant, grant.key, arrived);
        }
        // If the caller is gone, `send` hands the `Admitted` back as `Err` and
        // dropping it here drops its `Permit`, which already releases the
        // slot via `Permit::drop`. An explicit release here would double up:
        // this grant would be released twice for one occupy.
        let _ = respond.send(self.make_admitted(grant, admission, waited));
    }

    pub(crate) fn grant_fast(&mut self, req: AdmitRequest, respond: oneshot::Sender<Admitted>) {
        let slots = self.slots_for(req.slots);
        self.take_slots(slots);
        let charged = self
            .order
            .serve_now(req.tenant, req.key, f64::from(req.cost));
        let grant = Grant::new(req.tenant, req.key, req.session, false)
            .holding(slots)
            .billed(Some(charged));
        self.send(grant, respond, Admission::Fast, Duration::ZERO);
    }

    /// Give `req` the slot held for its session: it was never given back,
    /// so only the cost is billed. It goes ahead of anyone queued.
    pub(crate) fn grant_held(
        &mut self,
        hold: affinity::Hold,
        req: AdmitRequest,
        respond: oneshot::Sender<Admitted>,
    ) {
        let cost = f64::from(req.cost);
        let charged = self.order.serve_held(hold.tenant, hold.key, None, cost);
        let jumped = self.queued_total > 0;
        let grant = Grant::new(hold.tenant, hold.key, req.session, jumped).billed(Some(charged));
        self.send(grant, respond, Admission::Fast, Duration::ZERO);
    }

    pub(crate) fn enqueue(
        &mut self,
        req: AdmitRequest,
        respond: oneshot::Sender<Admitted>,
        enqueued: Instant,
        fast: bool,
    ) {
        let place = self.next_place(enqueued);
        self.order.enqueue(req.key, place);
        self.queues.entry(req.tenant).or_default().insert(
            req.key,
            Waiter {
                place,
                cost: req.cost,
                slots: req.slots,
                session: req.session,
                jumped: false,
                probed: false,
                passed: 0,
                enqueued,
                fast,
                charged: None,
                claimed: false,
                ticket: Ticket::NONE,
                respond,
            },
        );
        self.queued_total += 1;
    }

    /// Admit one queued waiter if the pool has a free slot. Waiters whose
    /// caller has gone are dropped on the way without being charged. Returns
    /// whether a grant happened, so the scheduler can account the global
    /// ceiling, and how many dead waiters were dropped.
    pub(crate) fn dispatch_one(&mut self, effective: usize) -> (bool, usize) {
        let (next, dropped) = self.take_next(effective);
        let Some((tenant, key, waiter)) = next else {
            return (false, dropped);
        };
        let waited = waiter.enqueued.elapsed();
        let grant = Grant::new(tenant, key, waiter.session, waiter.jumped)
            .holding(waiter.slots)
            .billed(waiter.charged);
        self.send(grant, waiter.respond, Admission::Queued, waited);
        (true, dropped)
    }

    /// Pick the next waiter the local limits allow and give it its local
    /// slot: dequeued, occupied and charged. Waiters whose caller has gone
    /// are dropped on the way; the count comes back with the pick.
    fn take_next(&mut self, effective: usize) -> (Option<(Uuid, Uuid, Waiter)>, usize) {
        self.take(effective, false)
    }

    /// Shared mode: [`Pool::take_next`] for a claim on the backend, which
    /// may yet be refused.
    pub(crate) fn take_claim(&mut self, effective: usize) -> (Option<(Uuid, Uuid, Waiter)>, usize) {
        self.take(effective, true)
    }

    fn take(&mut self, effective: usize, claim: bool) -> (Option<(Uuid, Uuid, Waiter)>, usize) {
        let mut dropped = 0;
        loop {
            if !self.fits(1, effective) || self.queued_total == 0 {
                return (None, dropped);
            }
            let Some((tenant, key)) = self.order.pick(effective) else {
                return (None, dropped);
            };
            let at = self.affinity.pick(
                self.queues[&tenant].keys[&key]
                    .iter()
                    .map(|w| (w.session.as_deref(), w.enqueued, w.passed)),
                Instant::now(),
            );
            // The pick waits for room for all its slots rather than letting
            // smaller requests past, which would starve a long prompt.
            let picked = &self.queues[&tenant].keys[&key][at];
            let slots = self.slots_for(picked.slots);
            if !picked.respond.is_closed() && !self.fits(slots, effective) {
                return (None, dropped);
            }
            let mut waiter = self.take_waiter(tenant, key, at);
            waiter.jumped = at > 0;
            if waiter.respond.is_closed() {
                dropped += 1;
                self.order.leave(key, waiter.place);
                continue;
            }
            self.serve(key, &mut waiter, claim);
            return (Some((tenant, key, waiter)), dropped);
        }
    }

    /// Take the waiter at `at` out of `key`'s queue under `tenant`.
    fn take_waiter(&mut self, tenant: Uuid, key: Uuid, at: usize) -> Waiter {
        let queue = self.queues.get_mut(&tenant).expect("waiter just found");
        let waiter = queue.pop_at(&key, at).expect("waiter just found");
        if queue.is_empty() {
            self.queues.remove(&tenant);
        }
        self.queued_total -= 1;
        waiter
    }

    /// Give `waiter` of `key`, just taken out of its queue, its slots.
    fn serve(&mut self, key: Uuid, waiter: &mut Waiter, claim: bool) {
        waiter.slots = self.slots_for(waiter.slots);
        self.take_slots(waiter.slots);
        let cost = f64::from(waiter.cost);
        waiter.charged = Some(self.order.serve(key, waiter.place, cost, claim));
        waiter.claimed = claim;
    }

    /// Shared mode: the claim for a waiter [`Pool::take_next`] or
    /// [`Pool::take_probe`] gave its local slot. With `holds`, it names the
    /// slot held for the waiter's session, if any; `redeem_only` claims that
    /// slot alone. `sibling_floor` is the model's other pool's floor here
    /// ([`Pool::floors`]), `None` while that pool is not on this replica.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim(
        &self,
        tenant: Uuid,
        key: Uuid,
        waiter: &Waiter,
        global_cap: usize,
        sibling_floor: Option<usize>,
        holds: bool,
        redeem_only: bool,
    ) -> SlotClaim {
        let background = self.key.is_background();
        let (pool_cap, global_cap) = if background {
            (
                background_cap(self.configured_cap, self.share),
                background_cap(global_cap, self.share),
            )
        } else {
            (self.configured_cap, global_cap)
        };
        let cap = |cap: Option<usize>| cap.filter(|cap| *cap > 0);
        SlotClaim {
            pool: self.key.slot_id(),
            tenant,
            key,
            slots: waiter.slots,
            pool_cap,
            global_cap,
            sibling: self.key.sibling().map(|k| k.slot_id()),
            background,
            tenant_cap: cap(self.order.tenant(&tenant).map(|t| t.cap)),
            key_cap: cap(self.order.keys.get(&key).map(|k| k.cap)),
            hold: waiter
                .session
                .as_deref()
                .filter(|_| holds)
                .map(|session| hold_id(&self.key, session)),
            redeem_only,
            starving: holds && self.starving(waiter),
            // Background work may wait on another replica only, whose pool
            // and share this replica cannot see: the floor at the default
            // share is kept for it.
            floor: if background {
                self.floor_at(self.configured_cap)
            } else {
                sibling_floor.unwrap_or_else(|| {
                    background_floor(self.configured_cap).min(background_cap(
                        self.configured_cap,
                        DEFAULT_BACKGROUND_SHARE,
                    ))
                })
            },
            model_cap: self.configured_cap,
        }
    }

    /// Shared mode: whether the pool has a request, `waiter` included, that
    /// has waited `max_bypass`. Its claims then make every replica give up
    /// the pool's held slots.
    fn starving(&self, waiter: &Waiter) -> bool {
        let now = Instant::now();
        self.affinity.aged(waiter.enqueued, now)
            || self
                .oldest_eligible()
                .is_some_and(|t| self.affinity.aged(t, now))
    }

    /// Shared mode: the backend granted `waiter`'s claim.
    pub(crate) fn confirm(&mut self, tenant: Uuid, key: Uuid, waiter: &Waiter) {
        if waiter.claimed {
            self.order.confirm(tenant, key);
        }
    }

    /// Shared mode: undo [`Pool::take_next`] for a waiter whose claim was
    /// refused or failed, putting it back in its place in the queue. A key
    /// that moved while its claim was out goes back in line under its new
    /// tenant.
    pub(crate) fn requeue(&mut self, claim: PendingClaim) {
        let PendingClaim {
            tenant,
            key,
            mut waiter,
        } = claim;
        self.in_flight = self.in_flight.saturating_sub(1);
        self.slots = self.slots.saturating_sub(waiter.slots);
        let charged = waiter.charged.take().expect("a claim was billed");
        self.order.refuse(&charged, waiter.place, waiter.claimed);
        waiter.claimed = false;
        waiter.fast = false;
        waiter.jumped = false;
        let owner = self.key_owner(&key, tenant);
        self.queues.entry(owner).or_default().insert(key, waiter);
        self.queued_total += 1;
    }

    /// Shared mode: what this pool holds, for a reconcile. Only called with
    /// no claim outstanding, so every local slot is a granted permit.
    pub(crate) fn holdings(&self) -> Option<PoolHoldings> {
        if self.in_flight == 0 {
            return None;
        }
        Some(PoolHoldings {
            pool: self.key.slot_id(),
            in_flight: self.in_flight,
            slots: self.slots,
            tenants: self
                .order
                .tenants
                .iter()
                .filter(|(_, t)| t.running > 0)
                .map(|(id, t)| (*id, t.running))
                .collect(),
            keys: self
                .order
                .keys
                .iter()
                .filter(|(_, k)| k.running > 0)
                .map(|(id, k)| (*id, k.running))
                .collect(),
        })
    }

    /// Drop every queued waiter whose caller has gone. Returns how many.
    pub(crate) fn prune_dead_waiters(&mut self) -> usize {
        let mut dropped: Vec<(Uuid, Place, Ticket)> = Vec::new();
        for queue in self.queues.values_mut() {
            for (key, deque) in &mut queue.keys {
                deque.retain(|w| {
                    let waits = !w.respond.is_closed();
                    if !waits {
                        dropped.push((*key, w.place, w.ticket));
                    }
                    waits
                });
            }
            queue.keys.retain(|_, d| !d.is_empty());
            queue.len = queue.keys.values().map(VecDeque::len).sum();
        }
        if dropped.is_empty() {
            return 0;
        }
        self.queues.retain(|_, q| !q.is_empty());
        self.queued_total = self.queued_total.saturating_sub(dropped.len());
        for (key, place, ticket) in &dropped {
            self.order.leave(*key, *place);
            self.drop_ticket(*ticket, true);
        }
        dropped.len()
    }

    /// Settle a finished request's bill. A grant is billed its estimated
    /// cost up front, mostly its prompt, which is all that is known then; a
    /// slot's real cost is how long it is held, which a long answer
    /// stretches. Unsettled, a key sending short prompts with long answers
    /// is billed a fraction of the slot time it takes and wins most freed
    /// slots. So the bill is trued up to the slot time held, at the pool's
    /// going rate of cost per slot-ms: the pool's total stays what was
    /// billed, and each tenant and key ends up billed by its share of slot
    /// time, over all the `slots` it held. A request that was pardoned
    /// ([`Pardon`]) comes with nothing charged and is left as billed.
    /// Returns what the bill comes to.
    pub(crate) fn settle(
        &mut self,
        charged: Option<&Charged>,
        held: Duration,
        slots: usize,
    ) -> Option<f64> {
        // Every finished request says how long a place is held, pardoned or not.
        self.held_ms = self.held_ms * SETTLE_DECAY + held.as_secs_f64() * 1000.0;
        self.held_n = self.held_n * SETTLE_DECAY + 1.0;
        let ms = held.as_secs_f64() * 1000.0 * slots.max(1) as f64;
        let charged = charged.filter(|c| c.cost > 0.0 && ms > 0.0)?;
        self.settled_cost = self.settled_cost * SETTLE_DECAY + charged.cost;
        self.settled_ms = self.settled_ms * SETTLE_DECAY + ms;
        let bill = ms * self.settled_cost / self.settled_ms;
        self.order.settle(charged, bill - charged.cost);
        Some(bill)
    }

    /// How long a request holds its place here, on average over roughly the
    /// last few hundred that finished. `None` until [`MIN_HOLDS`] have.
    pub(crate) fn mean_hold(&self) -> Option<Duration> {
        mean_hold(self.held_ms, self.held_n)
    }

    /// Whether every place is taken, so the next arrival waits: the model's
    /// whole pool against the cluster's count with shared slots (`shared`),
    /// this replica's share against its own count otherwise.
    pub(crate) fn full(&self, shared: bool) -> bool {
        match self.cluster_in_flight {
            Some(n) if shared => n >= self.configured_cap,
            _ => self.in_flight >= self.cap,
        }
    }

    /// Keys with a request waiting here. A key's emptied queue is removed, so
    /// the queues that remain are the keys that wait.
    pub(crate) fn waiting_keys(&self) -> usize {
        self.queues.values().map(|q| q.keys.len()).sum()
    }

    /// Give back one request's `slots`.
    pub(crate) fn release(&mut self, tenant: Uuid, key: Uuid, slots: usize) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.slots = self.slots.saturating_sub(slots);
        // Its place on a server is free again, unless the servers have
        // requests of their own queued to take it.
        if let Some(room) = self.server_room.as_mut().filter(|r| !r.queueing) {
            room.left += slots;
        }
        self.order.release(tenant, key);
    }

    /// A step of `session` finished in a slot of `tenant` and `key`: what
    /// becomes of the slot, given where a hold for the session's next step
    /// would be kept.
    pub(crate) fn finish_step(
        &mut self,
        tenant: Uuid,
        key: Uuid,
        session: Option<&str>,
        slots: usize,
        hold_in: HoldIn,
    ) -> StepEnd {
        // A hold keeps one slot; a request holding more gives them all back.
        if slots > 1 {
            return StepEnd::Release;
        }
        let now = Instant::now();
        let (Some(step), Some(session)) = (self.affinity.finished(session, now), session) else {
            return StepEnd::Release;
        };
        let aged = self
            .oldest_eligible()
            .is_some_and(|t| self.affinity.aged(t, now));
        match hold_in {
            _ if aged || self.key_passed_out(tenant, key) => StepEnd::Release,
            HoldIn::Pool if step.chained && self.affinity.can_hold(self.cap) => {
                self.affinity.hold(session, tenant, key, now);
                StepEnd::Held
            }
            // The step before may have run on another replica: the backend,
            // which saw it finish, decides whether this one chained onto it.
            HoldIn::Backend => StepEnd::HoldInBackend {
                session: session.to_string(),
                arrived: step.arrived,
            },
            _ => StepEnd::Release,
        }
    }

    /// Shared mode: take the first queued request of a session that has not
    /// yet tried for a slot held for it, and give it its local slot, for a
    /// claim on that held slot alone. Undone by [`Pool::requeue`].
    pub(crate) fn take_probe(&mut self) -> Option<(Uuid, Uuid, Waiter)> {
        let (tenant, key, at) = self.queues.iter().find_map(|(tenant, queue)| {
            queue.keys.iter().find_map(|(key, deque)| {
                deque
                    .iter()
                    .position(|w| w.session.is_some() && !w.probed && !w.respond.is_closed())
                    .filter(|_| !self.key_passed_out(*tenant, *key))
                    .map(|at| (*tenant, *key, at))
            })
        })?;
        // Read before the waiter leaves the queue, as it counts among those
        // it may have jumped.
        let oldest = self.oldest_eligible();
        let mut waiter = self.take_waiter(tenant, key, at);
        waiter.probed = true;
        waiter.jumped = oldest.is_some_and(|t| t < waiter.enqueued);
        self.serve(key, &mut waiter, true);
        Some((tenant, key, waiter))
    }

    /// Session affinity: a request of `key` that arrived at `arrived` was
    /// served, passing every request of the key queued before it. They are
    /// queued under the key's owner, which may not be the `tenant` whose
    /// slot served it.
    fn pass_earlier(&mut self, tenant: Uuid, key: Uuid, arrived: Instant) {
        if !self.affinity.on() {
            return;
        }
        let tenant = self.key_owner(&key, tenant);
        let Some(deque) = self
            .queues
            .get_mut(&tenant)
            .and_then(|q| q.keys.get_mut(&key))
        else {
            return;
        };
        for w in deque.iter_mut().take_while(|w| w.enqueued < arrived) {
            w.passed = w.passed.saturating_add(1);
        }
    }

    /// Session affinity: whether a queued request of `key` whose caller
    /// still waits has been passed as often as it may be. Then nothing more
    /// may pass it: no slot is held for the key, nor a held one taken.
    pub(crate) fn key_passed_out(&self, tenant: Uuid, key: Uuid) -> bool {
        self.queues
            .get(&self.key_owner(&key, tenant))
            .and_then(|q| q.keys.get(&key))
            .is_some_and(|d| {
                d.iter()
                    .any(|w| self.affinity.passed_out(w.passed) && !w.respond.is_closed())
            })
    }

    /// Arrival of the oldest request queued in the pool that a free slot
    /// would go to: its caller still waits and neither its tenant nor its
    /// key is at a cap. Holds only give way to those.
    pub(crate) fn oldest_eligible(&self) -> Option<Instant> {
        self.queues
            .iter()
            .filter(|(tenant, _)| self.order.tenant_has_room(tenant))
            .flat_map(|(_, q)| q.keys.iter())
            .filter(|(key, _)| self.order.key_has_room(key))
            .filter_map(|(_, d)| {
                d.iter()
                    .find(|w| !w.respond.is_closed())
                    .map(|w| w.enqueued)
            })
            .min()
    }

    /// The held slots to give back now: all of them once a request here has
    /// waited too long to keep yielding to them, and those of a key with a
    /// request that may be passed no more.
    pub(crate) fn holds_to_give_up(&mut self, now: Instant) -> Vec<affinity::Hold> {
        let aged = self
            .oldest_eligible()
            .is_some_and(|t| self.affinity.aged(t, now));
        if aged {
            return self.affinity.give_up();
        }
        let passed_out: Vec<Uuid> = self
            .affinity
            .holds()
            .filter(|h| self.key_passed_out(h.tenant, h.key))
            .map(|h| h.key)
            .collect();
        passed_out
            .into_iter()
            .flat_map(|key| self.affinity.give_up_key(key))
            .collect()
    }

    /// Hand held slots to queued requests of their sessions. Each keeps the
    /// slot it was held in, and its tenant, and is billed its cost there.
    /// The requests are looked for under the key's owner, where a key that
    /// moved since the slot was held is queued. Returns how many were
    /// granted and how many waiters whose caller had gone were dropped.
    pub(crate) fn redeem_queued(&mut self) -> (usize, usize) {
        let (mut granted, mut dropped) = (0, 0);
        let held: Vec<(String, Uuid, Uuid)> = self
            .affinity
            .holds()
            .map(|h| (h.session.clone(), h.tenant, h.key))
            .collect();
        for (session, tenant, key) in held {
            if self.key_passed_out(tenant, key) {
                continue;
            }
            let queued = self.key_owner(&key, tenant);
            let find = |pool: &Pool| {
                pool.queues
                    .get(&queued)
                    .and_then(|q| q.keys.get(&key))
                    .and_then(|d| {
                        d.iter()
                            .position(|w| w.session.as_deref() == Some(session.as_str()))
                    })
            };
            while let Some(at) = find(self) {
                let waiter = self.take_waiter(queued, key, at);
                if waiter.respond.is_closed() {
                    self.order.leave(key, waiter.place);
                    dropped += 1;
                    continue;
                }
                let hold = self
                    .affinity
                    .redeem(Some(&session))
                    .expect("hold just listed");
                let jumped = at > 0 || self.oldest_eligible().is_some_and(|t| t < waiter.enqueued);
                let (place, cost) = (Some(waiter.place), f64::from(waiter.cost));
                let charged = self.order.serve_held(tenant, key, place, cost);
                let waited = waiter.enqueued.elapsed();
                let grant =
                    Grant::new(hold.tenant, hold.key, waiter.session, jumped).billed(Some(charged));
                self.send(grant, waiter.respond, Admission::Queued, waited);
                granted += 1;
                break;
            }
        }
        (granted, dropped)
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.in_flight == 0 && self.slots == 0 && self.queued_total == 0
    }

    /// Whether this replica has nothing here and nothing on its way: no
    /// request, no waiter and no claim out. Its claims and releases are what
    /// bring a pool's cluster count, so a quiet pool hears of none.
    pub(crate) fn quiet(&self) -> bool {
        self.is_idle() && self.pending.is_empty()
    }

    /// Record whether the pool is in use, resetting its share history the
    /// first time it is found idle.
    pub(crate) fn settle_idle(&mut self) {
        if !self.is_idle() {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.reset();
            self.idle_since = Some(Instant::now());
        }
    }

    /// With nobody holding or waiting for a slot, no tenant has relative debt,
    /// so the history can go. Keeps the pool size.
    fn reset(&mut self) {
        self.order = Self::new_order(self.algorithm, self.divisor);
        self.queues.clear();
        self.forget_copy();
    }

    /// Per-group in-flight/queued totals, for the history sampler. Cheaper
    /// than [`Pool::snapshot`]: no tenant/key views. Only groups with
    /// in-flight or queued work are included.
    pub(crate) fn group_totals(&self) -> Vec<GroupSample> {
        let mut groups: Vec<GroupSample> = self
            .order
            .groups
            .iter()
            .filter(|(_, g)| g.running > 0 || g.waiting > 0)
            .map(|(name, g)| GroupSample {
                name: name.to_string(),
                in_flight: g.running,
                queued: g.waiting,
            })
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name));
        groups
    }

    /// The share split of this pool (see [`pool_shares`]), over every tenant
    /// and key with state.
    fn shares(&self) -> PoolShares {
        let group_weights: HashMap<String, i64> = self
            .order
            .groups
            .iter()
            .map(|(name, g)| (name.to_string(), g.weight))
            .collect();
        let tenants: Vec<ShareTenant<'_>> = self
            .tenants()
            .map(|(id, t)| ShareTenant {
                id: *id,
                group: &t.group,
                weight: t.weight,
                active: t.is_active(),
            })
            .collect();
        let keys: Vec<ShareKey> = self
            .order
            .keys
            .iter()
            .map(|(id, k)| ShareKey {
                id: *id,
                tenant: k.tenant,
                weight: k.weight,
                active: k.running > 0 || k.waiting() > 0,
            })
            .collect();
        pool_shares(self.algorithm, &group_weights, &tenants, &keys)
    }

    /// Every tenant with state, the quiet ones included.
    fn tenants(&self) -> impl Iterator<Item = (&Uuid, &order::Tenant)> {
        self.order.tenants.iter().chain(self.order.quiet.iter())
    }

    /// A key's in-flight and queued requests here.
    pub(crate) fn key_state(&self, key: &Uuid) -> (usize, usize) {
        let key = self.order.keys.get(key);
        key.map_or((0, 0), |k| (k.running, k.waiting()))
    }

    /// This pool in a [`ReplicaView`]: its totals, and the groups, tenants
    /// and keys with a request running or waiting, the busiest first within
    /// the pool's bounds and what is left of `budget`.
    /// `ordered`: the cluster's order decides, and is to be told of apart.
    pub(crate) fn view(&self, budget: &mut view::ViewBudget, ordered: bool) -> ReplicaPoolView {
        let mut tenants: Vec<ReplicaTenantView> = self
            .order
            .tenants
            .iter()
            .filter(|(_, t)| t.is_active())
            .map(|(id, t)| ReplicaTenantView {
                id: *id,
                group: t.group.to_string(),
                weight: t.weight,
                cap: (t.cap > 0).then_some(t.cap),
                in_flight: t.running,
                queued: t.waiting,
                served: t.v * t.weight as f64,
            })
            .collect();
        let limit = view::VIEW_MAX_TENANTS_PER_POOL.min(budget.tenants);
        let omitted_tenants =
            view::keep_busiest(&mut tenants, limit, |t| (t.in_flight + t.queued, t.id));
        budget.tenants -= tenants.len();

        let mut keys: Vec<ReplicaKeyView> = self
            .order
            .keys
            .iter()
            .filter(|(_, k)| k.running > 0 || k.waiting() > 0)
            .map(|(id, k)| ReplicaKeyView {
                id: *id,
                tenant: k.tenant,
                weight: k.weight,
                cap: (k.cap > 0).then_some(k.cap),
                in_flight: k.running,
                queued: k.waiting(),
                served: k.v * k.weight as f64,
                end_user: k.end_user.clone(),
            })
            .collect();
        let limit = view::VIEW_MAX_KEYS_PER_POOL.min(budget.keys);
        let omitted_keys = view::keep_busiest(&mut keys, limit, |k| (k.in_flight + k.queued, k.id));
        budget.keys -= keys.len();

        let mut groups: Vec<ReplicaGroupView> = self
            .order
            .groups
            .iter()
            .filter(|(_, g)| g.running > 0 || g.waiting > 0)
            .map(|(name, g)| ReplicaGroupView {
                name: name.to_string(),
                weight: g.weight,
                in_flight: g.running,
                queued: g.waiting,
                served: g.v * g.weight as f64,
            })
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name));

        let unlined = ordered.then(|| {
            let mut unlined = self.not_in_line();
            unlined
                .tenants
                .retain(|id, _| tenants.iter().any(|t| t.id == *id));
            unlined
                .keys
                .retain(|id, _| keys.iter().any(|k| k.id == *id));
            unlined
        });
        ReplicaPoolView {
            pool: self.key.slot_id(),
            configured_cap: self.reported_caps().1,
            in_flight: self.in_flight,
            slots: self.slots,
            queued: self.queued_total,
            groups,
            tenants,
            keys,
            omitted_tenants,
            omitted_keys,
            unlined: unlined.filter(|u| u.queued > 0),
        }
    }

    /// Who waits here and is not in the cluster's line yet.
    fn not_in_line(&self) -> view::Unlined {
        let mut out = view::Unlined::default();
        for (id, k) in &self.order.keys {
            let n = self.unlined(id, k.waiting());
            if n == 0 {
                continue;
            }
            out.queued += n;
            out.keys.insert(*id, n);
            *out.tenants.entry(k.tenant).or_default() += n;
            if let Some(t) = self.order.tenants.get(&k.tenant) {
                *out.groups.entry(t.group.to_string()).or_default() += n;
            }
        }
        out
    }

    /// `headroom` is the global ceiling's free slots, so group caps and
    /// borrowing are reported against the capacity actually enforced.
    /// The pool's state; its tenants and keys only when `members`.
    pub(crate) fn snapshot(&self, headroom: usize, members: bool) -> ModelPoolFairshare {
        let shares = self.shares();
        let (cap, configured_cap) = self.reported_caps();
        let group_caps = self.order.group_caps(self.effective_cap(cap, headroom));
        // A group kept only for its lead, with no tenant left, is not shown.
        let names: HashSet<&order::GroupId> = self.tenants().map(|(_, t)| &t.group).collect();
        let mut groups: Vec<GroupFairshare> = names
            .into_iter()
            .map(|name| {
                let g = &self.order.groups[name];
                let slot_cap = group_caps.get(name).copied().unwrap_or(0);
                GroupFairshare {
                    name: name.to_string(),
                    weight: g.weight,
                    in_flight: g.running,
                    queued: g.waiting,
                    slot_cap,
                    borrowed: g.running.saturating_sub(slot_cap),
                    served_tokens: g.v * g.weight as f64,
                    share_score: g.v,
                    weight_share: shares.group(name),
                }
            })
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name));

        let mut tenants: Vec<TenantFairshare> = self
            .tenants()
            .filter(|_| members)
            .map(|(id, t)| TenantFairshare {
                tenant_id: *id,
                fairshare_group: t.group.to_string(),
                weight: t.weight,
                max_in_flight: self.order.limit(t.cap),
                in_flight: t.running,
                queued: t.waiting,
                served_tokens: t.v * t.weight as f64,
                share_score: t.v,
                weight_share: shares.tenant(id),
            })
            .collect();
        tenants.sort_by(|a, b| {
            view::share_order(a.share_score, a.tenant_id, b.share_score, b.tenant_id)
        });

        let mut keys: Vec<KeyFairshare> = self
            .order
            .keys
            .iter()
            .filter(|_| members)
            .map(|(id, k)| KeyFairshare {
                key_id: *id,
                tenant_id: k.tenant,
                weight: k.weight,
                max_in_flight: self.order.limit(k.cap),
                in_flight: k.running,
                queued: k.waiting(),
                served_tokens: k.v * k.weight as f64,
                share_score: k.v,
                weight_share: shares.key(id),
                end_user: k.end_user.clone(),
            })
            .collect();
        keys.sort_by(|a, b| view::share_order(a.share_score, a.key_id, b.share_score, b.key_id));

        ModelPoolFairshare {
            model: self.model.clone(),
            cap,
            configured_cap,
            in_flight: self.in_flight,
            slots: self.slots,
            cluster_in_flight: self.cluster_in_flight,
            queued: self.queued_total,
            borrowed: groups.iter().map(|g| g.borrowed).sum(),
            held: self.affinity.held(),
            groups,
            tenants,
            keys,
        }
    }
}

#[cfg(test)]
mod tests;
