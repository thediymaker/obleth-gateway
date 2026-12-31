//! The order a pool's waiting requests are served in: which tenant's which
//! key goes next, what each has been billed, and where each starts.
//!
//! Plain functions over plain state: no clock, no I/O, no slots, and nothing
//! in a result depends on a map's iteration order, so the same calls lead to
//! the same decisions wherever they are made. How many requests may run is
//! the caller's business; the order knows of the caps of tenants and keys
//! only.
//!
//! # Standing
//! Groups compete with groups, the tenants of a scope with each other (a
//! group's under the hierarchical algorithm, all of the pool's under the
//! weighted one), and a tenant's keys with each other. Each has a standing:
//! the service it was billed, over its weight, counted from where it was
//! placed. The lowest goes next; equal ones go by the turn they were placed
//! in ([`PoolOrder::place`]).
//!
//! # Clocks
//! Every set of competitors has a clock, as in start-time fair queueing. It
//! moves with each grant up to the lowest standing among those waiting, or
//! to where the granted one began when none waits, and never back. One that
//! starts waiting is raised to the level: the clock, or the lowest one
//! waiting if the clock has passed it. So it carries no credit for time it
//! was away, and does not wait behind service given out before it came.
//!
//! The clock can sit ahead of everyone waiting, because it moves with a
//! grant whose bill is later settled lower or, when the shared backend
//! refuses it, undone. Starting at the clock itself, an arrival with nothing
//! running then waited for a backlogged key to catch up, tens of requests.
//!
//! # Caps
//! One held at a cap (or by a refusal of the shared backend) does not hold
//! the clock back, and gains no credit while it waits: its standing moves up
//! with the clock ([`catch_up`]). A slot taken by a claim still out with the
//! backend does not count for that, since a refusal can undo the claim's
//! bill but not a raise.
//!
//! # Parts
//! Under the hierarchical algorithm standing alone would let requests that
//! run long fill the pool before they are billed for it. So the pool's slots
//! are split among the groups that wait or run, by weight ([`Parts`]), and a
//! group's among its tenants. Whoever runs less than the whole slots of its
//! part goes first, then whoever runs less than its part rounded up, then
//! anyone: a slot nobody within a part wants is lent. The lowest standing
//! decides within each step, so what is left over when a part is not a whole
//! number goes around, and shares follow the weights over time.
//!
//! Everyone is sure of one slot, even one whose weight is worth less. Such a
//! slot is billed at the weight a slot stands for, as the others' are, or its
//! holder would run up a debt for as long as it has the slot, called in when
//! there are fewer slots than contenders and standing alone decides.
//!
//! Parts still let one be served before another that stands lower, and as
//! the pool grows and shrinks those turns can add up. So nobody keeps more
//! credit over one served by its part than [`CREDIT`] of its requests: that
//! is also how long, at most, the one served can be kept waiting for it.
//!
//! # Forgetting
//! A key or tenant with nothing waiting or running is forgotten once it is
//! at or below the level, where it would start again anyway. One above it
//! is kept for its lead, within bounds. Forgetting a tenant also forgets the
//! leads its keys have over each other, so one that was ahead when it went
//! quiet is left to the housekeeping ([`PoolOrder::forget_quiet_tenants`]),
//! not dropped by the first grant that catches up with it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use obleth_config::FairshareAlgorithm;
use uuid::Uuid;

use crate::algorithm::{slot_caps, Parts};
use crate::{replica_share, EndUser};

/// Most idle keys kept per tenant for the lead they have over its key
/// level. Past it, the key with the smallest lead is forgotten, which
/// forgives that lead.
pub(crate) const MAX_IDLE_KEYS_PER_TENANT: usize = 512;

/// The same for a pool's quiet tenants.
pub(crate) const MAX_QUIET_TENANTS: usize = 512;

/// How many of the smallest leads go at once when a pool is over
/// [`MAX_QUIET_TENANTS`], so ranking them is done once per batch.
const QUIET_TENANT_EVICT_BATCH: usize = MAX_QUIET_TENANTS / 8;

/// Idle keys a grant forgets at most, so that no grant is slow because many
/// caught up at once.
const FORGET_PER_GRANT: usize = 16;

/// How far below one that is served by its part another that waits may stand,
/// in requests of the one served. Few enough that nobody is shut out for
/// long over turns the parts gave it, and enough that long and short
/// requests taking turns do not reach it.
const CREDIT: f64 = 8.0;

pub type GroupId = Arc<str>;

/// A standing as a sort key.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Standing(pub(crate) f64);

impl Ord for Standing {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}
impl PartialOrd for Standing {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Standing {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Standing {}

/// A waiting request's place in line: the oldest goes first, and of two
/// that came together the one with the lower id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    /// When it arrived, on the caller's clock.
    pub(crate) arrival: u64,
    pub(crate) id: u64,
}

/// Whose a request is, with the weights and caps it came with. A cap of 0
/// is none.
pub(crate) struct Member<'a> {
    pub(crate) group: &'a str,
    pub(crate) group_weight: i64,
    pub(crate) tenant: Uuid,
    pub(crate) tenant_weight: i64,
    pub(crate) tenant_cap: usize,
    pub(crate) key: Uuid,
    pub(crate) key_weight: i64,
    pub(crate) key_cap: usize,
    pub(crate) end_user: Option<&'a EndUser>,
}

/// What a grant was billed, and to whom exactly. The records are named by
/// the turn they were placed in, so a bill settled or undone after a key or
/// tenant moved does not reach a standing that was never charged for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Charged {
    /// The ledger the bill is in: each pool's order has one, and a new one
    /// whenever it starts over.
    pub ledger: u64,
    pub group: (GroupId, u64),
    pub tenant: (Uuid, u64),
    pub key: (Uuid, u64),
    /// The group's, tenant's and key's weights then, or what the slot stood
    /// for where that is more.
    pub weights: [f64; 3],
    pub cost: f64,
}

/// How far ahead of the others each group, tenant and key of a pool is, to
/// start a new ledger from ([`PoolOrder::seed`]). A lead is standing above
/// the level, 0 or more.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderSeed {
    pub groups: Vec<SeedGroup>,
    pub tenants: Vec<SeedTenant>,
    pub keys: Vec<SeedKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeedGroup {
    pub name: String,
    pub weight: i64,
    pub lead: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeedTenant {
    pub id: Uuid,
    /// One of [`OrderSeed::groups`].
    pub group: String,
    pub weight: i64,
    pub cap: usize,
    pub lead: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeedKey {
    pub id: Uuid,
    /// One of [`OrderSeed::tenants`].
    pub tenant: Uuid,
    pub weight: i64,
    pub cap: usize,
    pub lead: f64,
}

/// Who is served next, and what a slot stands for among the groups and among
/// the tenants of that group.
struct Next {
    tenant: Uuid,
    key: Uuid,
    slot_weights: Option<[f64; 2]>,
}

/// The tenants that compete with each other.
#[derive(Debug, Default)]
pub(crate) struct Scope {
    pub(crate) clock: f64,
    /// The lowest standing among those waiting and not held, as of the last
    /// [`PoolOrder::scan`].
    low: Option<f64>,
    /// The weight one of its slots stands for, as of the last grant by parts
    /// ([`Parts::weight_of_a_slot`]).
    pub(crate) slot_weight: f64,
    /// Quiet tenants kept for their lead, by standing.
    quiet: BTreeSet<(Standing, Uuid)>,
}

impl Scope {
    fn level(&self) -> f64 {
        level(self.clock, self.low)
    }
}

fn level(clock: f64, low: Option<f64>) -> f64 {
    low.map_or(clock, |low| low.min(clock))
}

/// The weight a request of one with `running` requests, this one among them,
/// is billed at: its own, or what its slot stands for when it has that only
/// because everyone is sure of one.
fn billed_weight(weight: i64, running: usize, slot_weight: f64) -> f64 {
    let weight = weight as f64;
    if running == 1 && weight < slot_weight {
        slot_weight
    } else {
        weight
    }
}

/// Whoever waits but is held gains no credit meanwhile: as its clock moves,
/// its standing `v` is at least that. Applied when it matters, before `v` is
/// read or billed. `held`: the clock up to which it has been.
fn catch_up(v: &mut f64, held: &mut Option<f64>, clock: f64) {
    if held.is_some_and(|since| clock > since) {
        *v = v.max(clock);
        *held = Some(clock);
    }
}

fn caught_up(mut v: f64, mut held: Option<f64>, clock: f64) -> f64 {
    catch_up(&mut v, &mut held, clock);
    v
}

fn lower(low: &mut Option<f64>, v: f64) {
    *low = Some(low.map_or(v, |low| low.min(v)));
}

#[derive(Debug)]
pub(crate) struct Group {
    pub(crate) seq: u64,
    pub(crate) weight: i64,
    /// Standing.
    pub(crate) v: f64,
    pub(crate) scope: Scope,
    /// Set while it waits but is held (see [`catch_up`]).
    held: Option<f64>,
    /// One of its waiting tenants is not held, as of the last scan.
    open: bool,
    /// Its tenants' waiting and running requests.
    pub(crate) waiting: usize,
    pub(crate) running: usize,
    /// Its tenants with a record here.
    pub(crate) tenants: usize,
}

#[derive(Debug)]
pub(crate) struct Tenant {
    pub(crate) seq: u64,
    pub(crate) group: GroupId,
    pub(crate) weight: i64,
    pub(crate) cap: usize,
    pub(crate) v: f64,
    /// The clock of its keys.
    pub(crate) key_clock: f64,
    /// Requests waiting under its keys.
    pub(crate) waiting: usize,
    /// Requests running in its slots. A key that moves takes its waiting
    /// requests along, not its running ones.
    pub(crate) running: usize,
    /// Of `running`, claims out with the shared backend.
    out: usize,
    held: Option<f64>,
    /// Keys it owns, and of those the ones waiting and not held, next first,
    /// and the ones with nothing waiting or running, kept for their lead.
    pub(crate) keys: usize,
    ready: BTreeSet<(Standing, Place, Uuid)>,
    pub(crate) idle: BTreeSet<(Standing, Uuid)>,
}

impl Tenant {
    /// Nothing waits or runs under it, nor under a key it owns: one that
    /// moved here may still run in its old tenant's slot.
    fn is_quiet(&self) -> bool {
        self.waiting == 0 && self.running == 0 && self.idle.len() == self.keys
    }

    pub(crate) fn is_active(&self) -> bool {
        self.waiting > 0 || self.running > 0
    }

    /// The standing a key of it starts at.
    pub(crate) fn key_level(&self) -> f64 {
        level(self.key_clock, self.ready.first().map(|(v, _, _)| v.0))
    }
}

/// Where a key is kept among its tenant's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Seat {
    /// Nothing waits.
    Out,
    /// In `ready`, by its oldest waiting request.
    Ready(Place),
    /// Waiting, but held.
    Held,
    /// In `idle`.
    Idle,
}

#[derive(Debug)]
pub(crate) struct Key {
    pub(crate) seq: u64,
    /// The tenant that owns it: the one its latest request named.
    pub(crate) tenant: Uuid,
    pub(crate) weight: i64,
    pub(crate) cap: usize,
    pub(crate) v: f64,
    pub(crate) running: usize,
    out: usize,
    waiting: BTreeSet<Place>,
    held: Option<f64>,
    pub(crate) seat: Seat,
    /// The end user it stands for (dashboards only).
    pub(crate) end_user: Option<EndUser>,
}

impl Key {
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }
}

/// The order of one pool (see the module's text).
#[derive(Debug)]
pub(crate) struct PoolOrder {
    /// Names this ledger; a bill of another one means nothing here.
    ledger: u64,
    algorithm: FairshareAlgorithm,
    /// What the caps are divided by ([`replica_share`]).
    divisor: usize,
    /// The last turn given out.
    pub(crate) seq: u64,
    /// Requests waiting.
    waiting: usize,
    /// The tenants' one scope under the weighted algorithm.
    all: Scope,
    group_clock: f64,
    group_low: Option<f64>,
    /// [`Scope::slot_weight`], for the groups.
    pub(crate) group_slot_weight: f64,
    pub(crate) groups: HashMap<GroupId, Group>,
    /// Every tenant but the quiet ones, which each grant would otherwise
    /// walk past.
    pub(crate) tenants: HashMap<Uuid, Tenant>,
    pub(crate) quiet: HashMap<Uuid, Tenant>,
    pub(crate) keys: HashMap<Uuid, Key>,
    /// Keys with a claim out with the shared backend.
    claimed: HashSet<Uuid>,
    /// At their cluster-wide cap, as the shared backend said.
    blocked_tenants: HashSet<Uuid>,
    blocked_keys: HashSet<Uuid>,
}

impl PoolOrder {
    pub(crate) fn new(ledger: u64, algorithm: FairshareAlgorithm, divisor: usize) -> Self {
        PoolOrder {
            ledger,
            algorithm,
            divisor: divisor.max(1),
            seq: 0,
            waiting: 0,
            all: Scope::default(),
            group_clock: 0.0,
            group_low: None,
            group_slot_weight: 0.0,
            groups: HashMap::new(),
            tenants: HashMap::new(),
            quiet: HashMap::new(),
            keys: HashMap::new(),
            claimed: HashSet::new(),
            blocked_tenants: HashSet::new(),
            blocked_keys: HashSet::new(),
        }
    }

    // ---- who is who ---------------------------------------------------------

    /// Record whose the next request is. A weight counts from now on: what
    /// was served before is not weighed again. Returns the tenant the key
    /// moved from, if it did; its waiting requests have moved with it.
    pub(crate) fn meta(&mut self, m: &Member<'_>) -> Option<Uuid> {
        self.meta_running(m, [0, 0])
    }

    /// [`PoolOrder::meta`] where requests may run that this order never
    /// served: `running` is how many the tenant and the key have, for a
    /// record made now.
    pub(crate) fn meta_running(&mut self, m: &Member<'_>, running: [usize; 2]) -> Option<Uuid> {
        let group = self.meta_group(m.group, m.group_weight.max(1));
        self.meta_tenant(m, group, running[0]);
        self.meta_key(m, running[1])
    }

    /// The next turn: ties go by it, and bills name records by it.
    fn place(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn meta_group(&mut self, name: &str, weight: i64) -> GroupId {
        if let Some((id, _)) = self.groups.get_key_value(name) {
            let id = id.clone();
            self.groups.get_mut(&id).expect("just found").weight = weight;
            return id;
        }
        self.scan();
        let (id, v, seq) = (GroupId::from(name), self.group_level(), self.place());
        let group = Group {
            seq,
            weight,
            v,
            scope: Scope::default(),
            held: None,
            open: false,
            waiting: 0,
            running: 0,
            tenants: 0,
        };
        self.groups.insert(id.clone(), group);
        id
    }

    fn meta_tenant(&mut self, m: &Member<'_>, group: GroupId, running: usize) {
        self.wake(m.tenant);
        if let Some(t) = self.tenants.get_mut(&m.tenant) {
            t.weight = m.tenant_weight.max(1);
            t.cap = m.tenant_cap;
            if t.group != group {
                self.regroup(m.tenant, group);
            }
            return;
        }
        self.scan();
        let (v, seq) = (self.scope(&group).level(), self.place());
        let g = self.group_mut(&group);
        g.tenants += 1;
        g.running += running;
        let tenant = Tenant {
            seq,
            group,
            weight: m.tenant_weight.max(1),
            cap: m.tenant_cap,
            v,
            key_clock: 0.0,
            waiting: 0,
            running,
            out: 0,
            held: None,
            keys: 0,
            ready: BTreeSet::new(),
            idle: BTreeSet::new(),
        };
        self.tenants.insert(m.tenant, tenant);
    }

    fn meta_key(&mut self, m: &Member<'_>, running: usize) -> Option<Uuid> {
        if let Some(k) = self.keys.get_mut(&m.key) {
            k.weight = m.key_weight.max(1);
            if k.end_user.as_ref() != m.end_user {
                k.end_user = m.end_user.cloned();
            }
            let recapped = std::mem::replace(&mut k.cap, m.key_cap) != m.key_cap;
            let from = k.tenant;
            if from != m.tenant {
                self.move_key(m.key, from, m.tenant);
                return Some(from);
            }
            if recapped {
                self.seat(m.key);
            }
            return None;
        }
        let seq = self.place();
        let owner = self.tenant_mut(&m.tenant);
        owner.keys += 1;
        let key = Key {
            seq,
            tenant: m.tenant,
            weight: m.key_weight.max(1),
            cap: m.key_cap,
            v: owner.key_level(),
            running,
            out: 0,
            waiting: BTreeSet::new(),
            held: None,
            seat: Seat::Out,
            end_user: m.end_user.cloned(),
        };
        self.keys.insert(m.key, key);
        None
    }

    /// `id` moved to group `to`, with what it has waiting and running. Under
    /// the hierarchical algorithm it starts again at that group's level: its
    /// standing was on the old group's scale, where it neither held it back
    /// nor put it ahead of its new competitors.
    fn regroup(&mut self, id: Uuid, to: GroupId) {
        let t = self.tenant_mut(&id);
        let (waiting, running) = (t.waiting, t.running);
        let from = std::mem::replace(&mut t.group, to.clone());
        self.fewer_waiting_in(&from, waiting);
        let old = self.group_mut(&from);
        old.running -= running;
        old.tenants -= 1;
        // The level it finds is the others', so it is not counted yet.
        self.tenant_mut(&id).waiting = 0;
        self.waiting -= waiting;
        self.scan();
        let v = self.scope(&to).level();
        if waiting > 0 {
            self.raise_idle_group(&to);
        }
        self.waiting += waiting;
        let new = self.group_mut(&to);
        new.waiting += waiting;
        new.running += running;
        new.tenants += 1;
        self.tenant_mut(&id).waiting = waiting;
        if self.algorithm == FairshareAlgorithm::Hierarchical {
            let seq = self.place();
            let t = self.tenant_mut(&id);
            t.v = v;
            t.seq = seq;
            t.held = None;
        }
        self.scan();
        self.forget_group(&from);
    }

    /// `key` moved from one tenant to another, with what it has waiting. It
    /// starts again at its new tenant's key level.
    fn move_key(&mut self, key: Uuid, from: Uuid, to: Uuid) {
        self.wake(from);
        self.lift(key);
        let waiting = self.keys[&key].waiting.len();
        self.key_mut(&key).tenant = to;
        let old = self.tenant_mut(&from);
        old.keys -= 1;
        let old_group = old.group.clone();
        self.fewer_waiting(from, waiting);
        // Before the old group gives them up, so that a group whose requests
        // only change tenants is not taken for one that starts to wait.
        if waiting > 0 && self.tenants[&to].waiting == 0 {
            self.start_waiting(to);
        }
        self.fewer_waiting_in(&old_group, waiting);
        let seq = self.place();
        let owner = self.tenant_mut(&to);
        owner.keys += 1;
        owner.waiting += waiting;
        let (v, new_group) = (owner.key_level(), owner.group.clone());
        self.group_mut(&new_group).waiting += waiting;
        let k = self.key_mut(&key);
        k.v = v;
        k.seq = seq;
        k.held = None;
        k.seat = Seat::Out;
        self.seat(key);
        self.forget_tenant(from);
    }

    /// What the caps are divided by has changed.
    pub(crate) fn set_divisor(&mut self, divisor: usize) {
        self.divisor = divisor.max(1);
        let mut capped: Vec<Uuid> = self
            .keys
            .iter()
            .filter(|(_, k)| k.cap > 0 && !k.waiting.is_empty())
            .map(|(id, _)| *id)
            .collect();
        capped.sort();
        for key in capped {
            self.seat(key);
        }
    }

    /// The enforced part of `cap`; `None` without one.
    pub(crate) fn limit(&self, cap: usize) -> Option<usize> {
        (cap > 0).then(|| replica_share(cap, self.divisor))
    }

    fn under(&self, running: usize, cap: usize) -> bool {
        self.limit(cap).is_none_or(|limit| running < limit)
    }

    // ---- waiting ------------------------------------------------------------

    /// A request of `key` waits. Whoever had nothing waiting until now is
    /// raised to its level.
    pub(crate) fn enqueue(&mut self, key: Uuid, place: Place) {
        let tenant = self.keys[&key].tenant;
        if self.tenants[&tenant].waiting == 0 {
            self.start_waiting(tenant);
        }
        if self.keys[&key].waiting.is_empty() {
            self.raise_key(key);
        }
        self.insert(key, place);
    }

    /// The request at `place` is no longer waiting, and was not served: its
    /// caller has gone.
    pub(crate) fn leave(&mut self, key: Uuid, place: Place) {
        self.remove(key, place);
        self.seat(key);
        let tenant = self.keys[&key].tenant;
        self.forget_key(key);
        self.forget_tenant(tenant);
    }

    /// Raise `tenant`, which has nothing waiting, and its group if that has
    /// nothing waiting either.
    fn start_waiting(&mut self, tenant: Uuid) {
        self.scan();
        let group = self.tenants[&tenant].group.clone();
        self.raise_idle_group(&group);
        self.raise_tenant(tenant);
    }

    /// After a scan.
    fn raise_tenant(&mut self, tenant: Uuid) {
        let level = self.scope(&self.tenants[&tenant].group).level();
        let t = self.tenant_mut(&tenant);
        t.v = t.v.max(level);
        t.held = None;
    }

    /// After a scan: raise `group` if it has nothing waiting.
    fn raise_idle_group(&mut self, group: &GroupId) {
        let level = self.group_level();
        let g = self.group_mut(group);
        if g.waiting == 0 {
            g.v = g.v.max(level);
            g.held = None;
        }
    }

    fn raise_key(&mut self, key: Uuid) {
        self.lift(key);
        let level = self.tenants[&self.keys[&key].tenant].key_level();
        let k = self.key_mut(&key);
        k.v = k.v.max(level);
        k.seat = Seat::Out;
    }

    fn insert(&mut self, key: Uuid, place: Place) {
        self.key_mut(&key).waiting.insert(place);
        let t = self.owner_mut(key);
        t.waiting += 1;
        let group = t.group.clone();
        self.group_mut(&group).waiting += 1;
        self.waiting += 1;
        self.seat(key);
    }

    /// Take `place` out of the line. The caller seats the key again.
    fn remove(&mut self, key: Uuid, place: Place) {
        if !self.key_mut(&key).waiting.remove(&place) {
            debug_assert!(false, "a request left a line it was not in");
            return;
        }
        let tenant = self.keys[&key].tenant;
        self.fewer_waiting(tenant, 1);
        let group = self.tenants[&tenant].group.clone();
        self.fewer_waiting_in(&group, 1);
        self.waiting -= 1;
    }

    fn fewer_waiting(&mut self, tenant: Uuid, n: usize) {
        let clock = self.scope(&self.tenants[&tenant].group).clock;
        let t = self.tenant_mut(&tenant);
        catch_up(&mut t.v, &mut t.held, clock);
        t.waiting -= n;
        if t.waiting == 0 {
            t.held = None;
        }
    }

    fn fewer_waiting_in(&mut self, group: &GroupId, n: usize) {
        let clock = self.group_clock;
        let g = self.group_mut(group);
        catch_up(&mut g.v, &mut g.held, clock);
        g.waiting -= n;
        if g.waiting == 0 {
            g.held = None;
        }
    }

    // ---- running ------------------------------------------------------------

    /// Serve the request waiting at `place`: it leaves the line for a slot
    /// of its key's tenant and is billed. `claim`: the shared backend may
    /// yet refuse the slot; [`PoolOrder::confirm`] or [`PoolOrder::refuse`]
    /// follows.
    pub(crate) fn serve(&mut self, key: Uuid, place: Place, cost: f64, claim: bool) -> Charged {
        let tenant = self.keys[&key].tenant;
        self.remove(key, place);
        self.occupy(tenant, key, claim);
        self.charge(tenant, key, cost, true)
    }

    /// Serve a request that never waited, in a slot of `tenant`. Whoever has
    /// nothing running either is raised first: had it been forgotten, it
    /// would start there.
    pub(crate) fn serve_now(&mut self, tenant: Uuid, key: Uuid, cost: f64) -> Charged {
        let quiet = |waiting: usize, running: usize| waiting == 0 && running == 0;
        let t = &self.tenants[&tenant];
        let group = t.group.clone();
        let (raise_tenant, g) = (quiet(t.waiting, t.running), &self.groups[&group]);
        let raise_group = quiet(g.waiting, g.running);
        if raise_tenant || raise_group {
            self.scan();
        }
        if raise_group {
            self.raise_idle_group(&group);
        }
        if raise_tenant {
            self.raise_tenant(tenant);
        }
        let k = &self.keys[&key];
        if quiet(k.waiting.len(), k.running) {
            self.raise_key(key);
        }
        self.occupy(tenant, key, false);
        self.charge(tenant, key, cost, false)
    }

    /// Serve a request in a slot of `tenant` and `key` that was held for it:
    /// the slot was never given back, so only the bill is new. `place`:
    /// where the request waited, under the key's owner, if it did.
    pub(crate) fn serve_held(
        &mut self,
        tenant: Uuid,
        key: Uuid,
        place: Option<Place>,
        cost: f64,
    ) -> Charged {
        if let Some(place) = place {
            self.remove(key, place);
        }
        self.charge(tenant, key, cost, false)
    }

    fn occupy(&mut self, tenant: Uuid, key: Uuid, claim: bool) {
        let out = usize::from(claim);
        let k = self.key_mut(&key);
        k.running += 1;
        k.out += out;
        let t = self.tenant_mut(&tenant);
        t.running += 1;
        t.out += out;
        let group = t.group.clone();
        self.group_mut(&group).running += 1;
        if claim {
            self.claimed.insert(key);
        }
    }

    /// Bill `cost` to `key`, `tenant` and its group, and move their clocks.
    /// `picked`: it was this one's turn ([`PoolOrder::pick`]), so what the
    /// others are ahead of it in credit is bounded ([`CREDIT`]). One served
    /// in a slot held for it took nobody's turn by its part.
    ///
    /// The clocks are not held back by requests still running. That keeps
    /// one that arrives from being credited with time before it came, at a
    /// cost to one that sends one request at a time next to a backlogged
    /// one: it comes back level each time, and gets about one request for
    /// each of the other's, whatever its weight or request size.
    fn charge(&mut self, tenant: Uuid, key: Uuid, cost: f64, picked: bool) -> Charged {
        self.lift(key);
        let group = self.tenants[&tenant].group.clone();
        self.catch_up_held(&group, tenant, key);
        let (t, k) = (&self.tenants[&tenant], &self.keys[&key]);
        let g = &self.groups[&t.group];
        let charged = Charged {
            ledger: self.ledger,
            group: (group, g.seq),
            tenant: (tenant, t.seq),
            key: (key, k.seq),
            weights: [
                billed_weight(g.weight, g.running, self.group_slot_weight),
                billed_weight(t.weight, t.running, g.scope.slot_weight),
                k.weight as f64,
            ],
            cost,
        };
        let (group_began, tenant_began, key_began) = (g.v, t.v, k.v);
        let group = &charged.group.0;

        let g = self.group_mut(group);
        g.v += cost / charged.weights[0];
        self.tenant_mut(&tenant).v += cost / charged.weights[1];
        self.key_mut(&key).v += cost / charged.weights[2];
        if picked && self.algorithm == FairshareAlgorithm::Hierarchical {
            let least = group_began - CREDIT * cost / charged.weights[0];
            for g in self.groups.values_mut().filter(|g| g.waiting > 0) {
                g.v = g.v.max(least);
            }
            let least = tenant_began - CREDIT * cost / charged.weights[1];
            let waiting = |t: &&mut Tenant| t.waiting > 0 && t.group == *group;
            for t in self.tenants.values_mut().filter(waiting) {
                t.v = t.v.max(least);
            }
        }
        self.put(key);
        self.seat(key);

        let owner = self.owner_mut(key);
        let target = owner.ready.first().map_or(key_began, |(v, _, _)| v.0);
        if target > owner.key_clock {
            owner.key_clock = target;
            let owner = self.keys[&key].tenant;
            self.forget_idle_keys(owner);
        }

        self.scan();
        self.group_clock = self.group_clock.max(self.group_low.unwrap_or(group_began));
        let scope = self.scope_mut(group);
        scope.clock = scope.clock.max(scope.low.unwrap_or(tenant_began));
        self.forget_empty_groups();
        charged
    }

    /// A request running in a slot of `tenant` and `key` has ended.
    pub(crate) fn release(&mut self, tenant: Uuid, key: Uuid) {
        self.vacate(tenant, key, false);
        let owner = self.keys.get(&key).map(|k| k.tenant);
        if owner.is_some() {
            self.seat(key);
            self.forget_key(key);
        }
        // The key's owner too: it may have been kept for this request only.
        for id in owner
            .into_iter()
            .chain((owner != Some(tenant)).then_some(tenant))
        {
            self.forget_tenant(id);
        }
    }

    fn vacate(&mut self, tenant: Uuid, key: Uuid, claim: bool) {
        let out = usize::from(claim);
        if let Some(k) = self.keys.get_mut(&key) {
            k.running = k.running.saturating_sub(1);
            k.out = k.out.saturating_sub(out);
            if k.out == 0 {
                self.claimed.remove(&key);
            }
        }
        if let Some(t) = self.tenants.get_mut(&tenant).filter(|t| t.running > 0) {
            t.running -= 1;
            t.out = t.out.saturating_sub(out);
            let group = t.group.clone();
            self.group_mut(&group).running -= 1;
        }
    }

    /// Change a bill by `delta`: settle it to what the request really took,
    /// or undo it. It reaches the records that were charged, where they still
    /// stand as they were placed then, and no others. `false`: the bill is in
    /// another ledger, and nothing changed.
    pub(crate) fn settle(&mut self, at: &Charged, delta: f64) -> bool {
        if at.ledger != self.ledger {
            return false;
        }
        let same_group = |g: &&mut Group| g.seq == at.group.1;
        let clock = self.group_clock;
        if let Some(g) = self.groups.get_mut(&at.group.0).filter(same_group) {
            catch_up(&mut g.v, &mut g.held, clock);
            g.v += delta / at.weights[0];
        }
        let (id, seq) = at.tenant;
        let by = delta / at.weights[1];
        let clock = self.tenants.get(&id).map(|t| self.scope(&t.group).clock);
        if let Some(t) = self.tenants.get_mut(&id).filter(|t| t.seq == seq) {
            catch_up(&mut t.v, &mut t.held, clock.unwrap_or(0.0));
            t.v += by;
        } else if let Some(t) = self.quiet.get_mut(&id).filter(|t| t.seq == seq) {
            let (before, group) = (t.v, t.group.clone());
            t.v += by;
            let after = t.v;
            let quiet = &mut self.scope_mut(&group).quiet;
            quiet.remove(&(Standing(before), id));
            quiet.insert((Standing(after), id));
        }
        let (id, seq) = at.key;
        if self.keys.get(&id).is_some_and(|k| k.seq == seq) {
            self.lift(id);
            let clock = self.owner_mut(id).key_clock;
            let k = self.key_mut(&id);
            catch_up(&mut k.v, &mut k.held, clock);
            k.v += delta / at.weights[2];
            self.put(id);
        }
        true
    }

    /// Bill `amount` to `tenant` and `key` as they stand now, whatever they
    /// were billed before: for a request whose own bill is in another ledger.
    pub(crate) fn bill(&mut self, tenant: Uuid, key: Uuid, amount: f64) {
        let Some(t) = self.tenant(&tenant) else {
            return;
        };
        let g = &self.groups[&t.group];
        let k = self.keys.get(&key).filter(|k| k.tenant == tenant);
        let at = Charged {
            ledger: self.ledger,
            group: (t.group.clone(), g.seq),
            tenant: (tenant, t.seq),
            // No record has turn 0.
            key: (key, k.map_or(0, |k| k.seq)),
            weights: [
                g.weight as f64,
                t.weight as f64,
                k.map_or(1.0, |k| k.weight as f64),
            ],
            cost: amount,
        };
        self.settle(&at, amount);
    }

    /// How many requests run under these `tenants` and `keys` now, where
    /// something else than [`PoolOrder::release`] changed that. Those it does
    /// not know are left out.
    pub(crate) fn recount(&mut self, tenants: &[(Uuid, usize)], keys: &[(Uuid, usize)]) {
        let mut by_turn: Vec<(u64, Uuid)> = Vec::new();
        for (id, running) in tenants {
            if *running > 0 {
                self.wake(*id);
            }
            let Some(t) = self.tenants.get_mut(id) else {
                continue;
            };
            let before = std::mem::replace(&mut t.running, *running);
            by_turn.push((t.seq, *id));
            let group = t.group.clone();
            let g = self.group_mut(&group);
            g.running = g.running + running - before;
        }
        by_turn.sort();
        let mut key_turns: Vec<(u64, Uuid)> = Vec::new();
        for (id, running) in keys {
            if let Some(k) = self.keys.get_mut(id) {
                k.running = *running;
                key_turns.push((k.seq, *id));
                let owner = k.tenant;
                if *running > 0 {
                    self.wake(owner);
                }
            }
        }
        key_turns.sort();
        // Every key has its seat before one is forgotten: what is forgotten
        // depends on the lowest one that waits.
        for (_, id) in &key_turns {
            self.seat(*id);
        }
        let owners = key_turns.iter().map(|(_, id)| self.keys[id].tenant);
        let mut quiet: Vec<Uuid> = owners.collect();
        for (_, id) in &key_turns {
            if self.keys.contains_key(id) {
                self.forget_key(*id);
            }
        }
        quiet.extend(by_turn.iter().map(|(_, id)| *id));
        for id in quiet {
            self.forget_tenant(id);
        }
    }

    /// Start from what another ledger knew: whoever was ahead there is ahead
    /// here by as much. Nobody is moved back. `running` is how many requests
    /// a tenant (`true`) or key has now.
    pub(crate) fn seed(&mut self, seed: &OrderSeed, running: &dyn Fn(&Uuid, bool) -> usize) {
        for g in &seed.groups {
            if !self.groups.contains_key(g.name.as_str()) {
                self.meta_group(&g.name, g.weight.max(1));
            }
        }
        let member = |t: &SeedTenant| Member {
            group: "",
            group_weight: 1,
            tenant: t.id,
            tenant_weight: t.weight,
            tenant_cap: t.cap,
            key: Uuid::nil(),
            key_weight: 1,
            key_cap: 0,
            end_user: None,
        };
        for t in &seed.tenants {
            let group = self.groups.get_key_value(t.group.as_str());
            let group = group.map(|(id, _)| id.clone());
            if let (None, Some(group)) = (self.tenant(&t.id), group) {
                self.meta_tenant(&member(t), group, running(&t.id, true));
            }
        }
        for k in &seed.keys {
            if self.keys.contains_key(&k.id) || self.tenant(&k.tenant).is_none() {
                continue;
            }
            self.wake(k.tenant);
            let member = Member {
                group: "",
                group_weight: 1,
                tenant: k.tenant,
                tenant_weight: 1,
                tenant_cap: 0,
                key: k.id,
                key_weight: k.weight,
                key_cap: k.cap,
                end_user: None,
            };
            self.meta_key(&member, running(&k.id, false));
        }

        // Every level is read before anyone is raised.
        self.scan();
        let group_level = self.group_level();
        let tenants = seed.tenants.iter().filter_map(|t| {
            let known = self.tenant(&t.id)?;
            Some((t.id, self.scope(&known.group).level() + t.lead))
        });
        let tenants: Vec<(Uuid, f64)> = tenants.collect();
        let keys = seed.keys.iter().filter_map(|k| {
            let known = self.keys.get(&k.id).filter(|now| now.tenant == k.tenant)?;
            let owner = self.tenant(&known.tenant).expect("a key has a tenant");
            Some((k.id, owner.key_level() + k.lead))
        });
        let keys: Vec<(Uuid, f64)> = keys.collect();
        let clock = self.group_clock;
        for g in &seed.groups {
            if let Some(known) = self.groups.get_mut(g.name.as_str()) {
                catch_up(&mut known.v, &mut known.held, clock);
                known.v = known.v.max(group_level + g.lead);
            }
        }
        for (id, at_least) in &tenants {
            self.wake(*id);
            let clock = self.scope(&self.tenants[id].group).clock;
            let t = self.tenant_mut(id);
            catch_up(&mut t.v, &mut t.held, clock);
            t.v = t.v.max(*at_least);
        }
        for (id, at_least) in &keys {
            self.lift(*id);
            let clock = self.owner_mut(*id).key_clock;
            let k = self.key_mut(id);
            catch_up(&mut k.v, &mut k.held, clock);
            k.v = k.v.max(*at_least);
            self.put(*id);
        }

        for (id, _) in &keys {
            if self.keys.contains_key(id) {
                self.forget_key(*id);
            }
        }
        let owners = seed.keys.iter().map(|k| k.tenant);
        for id in tenants.iter().map(|(id, _)| *id).chain(owners) {
            self.forget_tenant(id);
        }
        self.scan();
        self.forget_empty_groups();
    }

    // ---- claims on the shared backend ---------------------------------------

    /// The backend granted the slot claimed for a request of `key`: from now
    /// on it counts against the caps like any other.
    pub(crate) fn confirm(&mut self, tenant: Uuid, key: Uuid) {
        if let Some(t) = self.tenants.get_mut(&tenant) {
            t.out = t.out.saturating_sub(1);
        }
        let Some(k) = self.keys.get_mut(&key) else {
            return;
        };
        k.out = k.out.saturating_sub(1);
        if k.out == 0 {
            self.claimed.remove(&key);
        }
        self.seat(key);
    }

    /// The backend refused the slot a request was served, or was asked for
    /// it in vain: undo its bill and put it back in its place, under the
    /// tenant that owns its key now. It has not been away, so it is not
    /// raised; only a tenant, group or key it was not billed to takes it in
    /// like an arrival. `claim` as in [`PoolOrder::serve`].
    pub(crate) fn refuse(&mut self, at: &Charged, place: Place, claim: bool) {
        let (tenant, key) = (at.tenant.0, at.key.0);
        self.vacate(tenant, key, claim);
        self.settle(at, -at.cost);
        let owner = self.keys[&key].tenant;
        let t = &self.tenants[&owner];
        let group = t.group.clone();
        let new_tenant = t.waiting == 0 && (owner, t.seq) != at.tenant;
        let g = &self.groups[&group];
        let new_group = g.waiting == 0 && (&at.group.0, at.group.1) != (&group, g.seq);
        if new_tenant || new_group {
            self.scan();
        }
        if new_group {
            self.raise_idle_group(&group);
        }
        if new_tenant {
            self.raise_tenant(owner);
        }
        let k = &self.keys[&key];
        if k.waiting.is_empty() && k.seq != at.key.1 {
            self.raise_key(key);
        }
        self.insert(key, place);
        if owner != tenant {
            self.forget_tenant(tenant);
        }
    }

    /// The backend refused `tenant` for its cluster-wide cap: it is held
    /// until [`PoolOrder::unblock`].
    pub(crate) fn block_tenant(&mut self, tenant: Uuid) {
        self.blocked_tenants.insert(tenant);
    }

    /// The same for a key.
    pub(crate) fn block_key(&mut self, key: Uuid) {
        self.blocked_keys.insert(key);
        if self.keys.contains_key(&key) {
            self.seat(key);
        }
    }

    /// Something may have been freed in the cluster.
    pub(crate) fn unblock(&mut self) {
        self.blocked_tenants.clear();
        let mut keys: Vec<Uuid> = self.blocked_keys.drain().collect();
        keys.sort();
        for key in keys {
            if self.keys.contains_key(&key) {
                self.seat(key);
            }
        }
    }

    // ---- who goes next ------------------------------------------------------

    /// Whether `tenant` may have one more request running, as far as its own
    /// cap goes.
    pub(crate) fn tenant_has_room(&self, tenant: &Uuid) -> bool {
        !self.blocked_tenants.contains(tenant)
            && self
                .tenants
                .get(tenant)
                .is_none_or(|t| self.under(t.running, t.cap))
    }

    /// The same for a key.
    pub(crate) fn key_has_room(&self, key: &Uuid) -> bool {
        !self.blocked_keys.contains(key)
            && self
                .keys
                .get(key)
                .is_none_or(|k| self.under(k.running, k.cap))
    }

    /// Whether `key` is held: at its cap, not counting its claims out with
    /// the backend, or blocked.
    fn key_held(&self, id: &Uuid) -> bool {
        self.blocked_keys.contains(id)
            || self
                .keys
                .get(id)
                .is_some_and(|k| !self.under(k.running - k.out, k.cap))
    }

    /// The key `t` would be served through. Only claims still out can leave
    /// a key in `ready` at its cap, so this skips a few at most.
    fn next_key(&self, t: &Tenant) -> Option<Uuid> {
        t.ready
            .iter()
            .map(|(_, _, key)| *key)
            .find(|key| !self.claimed.contains(key) || self.key_has_room(key))
    }

    fn can_be_served(&self, id: &Uuid, t: &Tenant) -> bool {
        t.waiting > 0
            && self.under(t.running, t.cap)
            && !self.blocked_tenants.contains(id)
            && self.next_key(t).is_some()
    }

    /// The tenant and key whose request goes next, with `effective` slots to
    /// fill. [`PoolOrder::serve`] follows, unless its caller has gone.
    pub(crate) fn pick(&mut self, effective: usize) -> Option<(Uuid, Uuid)> {
        let next = self.next(effective)?;
        if let Some([groups, tenants]) = next.slot_weights {
            self.group_slot_weight = groups;
            let group = self.tenants[&next.tenant].group.clone();
            self.group_mut(&group).scope.slot_weight = tenants;
        }
        Some((next.tenant, next.key))
    }

    /// Whom [`PoolOrder::pick`] would give, for a caller that only asks.
    pub(crate) fn peek(&mut self, effective: usize) -> Option<(Uuid, Uuid)> {
        let next = self.next(effective)?;
        Some((next.tenant, next.key))
    }

    fn next(&mut self, effective: usize) -> Option<Next> {
        if self.waiting == 0 {
            return None;
        }
        self.scan();
        let (tenant, slot_weights) = match self.algorithm {
            FairshareAlgorithm::Weighted => {
                let open = |(id, t): &(&Uuid, &Tenant)| self.can_be_served(id, t);
                let open = self.tenants.iter().filter(open);
                let (id, _) = open.min_by_key(|(_, t)| (Standing(t.v), t.seq))?;
                (*id, None)
            }
            FairshareAlgorithm::Hierarchical => {
                let (id, slot_weights) = self.next_by_parts(effective.max(1))?;
                (id, Some(slot_weights))
            }
        };
        let key = self.next_key(&self.tenants[&tenant])?;
        Some(Next {
            tenant,
            key,
            slot_weights,
        })
    }

    /// The tenant to serve, and what a slot stands for among the groups and
    /// in its group. See the module's text on parts.
    fn next_by_parts(&self, effective: usize) -> Option<(Uuid, [f64; 2])> {
        // 0 within the whole slots of its part, 1 within the odd one, 2 on
        // what others leave.
        let step = |parts: &Parts, running: usize, weight: i64| {
            u8::from(running >= parts.sure(weight)) + u8::from(running >= parts.at_most(weight))
        };
        let active = |g: &&Group| g.waiting > 0 || g.running > 0;
        let weights = self.groups.values().filter(active).map(|g| g.weight);
        let parts = Parts::of(effective, &weights.collect::<Vec<_>>());
        let mut line: Vec<(u8, Standing, u64, &GroupId)> = self
            .groups
            .iter()
            .filter(|(_, g)| g.waiting > 0)
            .map(|(name, g)| {
                (
                    step(&parts, g.running, g.weight),
                    Standing(g.v),
                    g.seq,
                    name,
                )
            })
            .collect();
        line.sort();
        for (_, _, _, name) in line {
            let g = &self.groups[name];
            let members: Vec<(&Uuid, &Tenant)> = self
                .tenants
                .iter()
                .filter(|(_, t)| Arc::ptr_eq(&t.group, name) && t.is_active())
                .collect();
            let sure = parts.sure(g.weight);
            let weights: Vec<i64> = members.iter().map(|(_, t)| t.weight).collect();
            let split = Parts::of(sure, &weights);
            // Slots a group has beyond its sure ones come and go, so its
            // tenants' odd ones are counted from those only.
            let odd = u8::from(g.running >= sure);
            let next = members
                .iter()
                .filter(|(id, t)| self.can_be_served(id, t))
                .min_by_key(|(_, t)| {
                    let step = match step(&split, t.running, t.weight) {
                        1 => 1 + odd,
                        step => step,
                    };
                    (step, Standing(t.v), t.seq)
                });
            if let Some((id, _)) = next {
                return Some((**id, [parts.weight_of_a_slot(), split.weight_of_a_slot()]));
            }
        }
        None
    }

    /// The groups with a request waiting or running, next first.
    fn active_groups(&self) -> Vec<(GroupId, &Group)> {
        let mut groups: Vec<(GroupId, &Group)> = self
            .groups
            .iter()
            .filter(|(_, g)| g.waiting > 0 || g.running > 0)
            .map(|(name, g)| (name.clone(), g))
            .collect();
        groups.sort_by_key(|(_, g)| (Standing(g.v), g.seq));
        groups
    }

    /// Each active group's part of `effective` slots, rounded: what a page
    /// shows, and up to where a request is served without a look at the line.
    pub(crate) fn group_caps(&self, effective: usize) -> HashMap<GroupId, usize> {
        slot_caps(effective, &weighted(&self.active_groups(), |g| g.weight))
    }

    /// Find who is held, raise who no longer is, and note the lowest
    /// standing of every scope. Everything that needs a level starts here.
    fn scan(&mut self) {
        self.all.low = None;
        self.group_low = None;
        for g in self.groups.values_mut() {
            g.scope.low = None;
            g.open = false;
        }
        if self.waiting == 0 {
            return;
        }
        // A refused claim goes back in line under its key's owner, so an
        // owner whose last waiting request that could be served is out as a
        // claim still waits.
        let claimants: HashSet<Uuid> = self
            .claimed
            .iter()
            .filter(|key| !self.key_held(key))
            .map(|key| self.keys[key].tenant)
            .collect();
        let weighted = self.algorithm == FairshareAlgorithm::Weighted;
        let divisor = self.divisor;
        for (id, t) in self.tenants.iter_mut().filter(|(_, t)| t.waiting > 0) {
            let g = self.groups.get_mut(&t.group).expect("a tenant has a group");
            let held = (t.cap > 0 && t.running - t.out >= replica_share(t.cap, divisor))
                || (t.ready.is_empty() && !claimants.contains(id))
                || self.blocked_tenants.contains(id);
            g.open |= !held;
            let scope = if weighted {
                &mut self.all
            } else {
                &mut g.scope
            };
            catch_up(&mut t.v, &mut t.held, scope.clock);
            if held {
                t.held.get_or_insert(scope.clock);
            } else {
                t.held = None;
                lower(&mut scope.low, t.v);
            }
        }
        let clock = self.group_clock;
        for g in self.groups.values_mut().filter(|g| g.waiting > 0) {
            catch_up(&mut g.v, &mut g.held, clock);
            if g.open {
                g.held = None;
                lower(&mut self.group_low, g.v);
            } else {
                g.held.get_or_insert(clock);
            }
        }
    }

    /// Bring those of `group`, `tenant` and `key` that are held up to their
    /// clocks, before they are billed.
    fn catch_up_held(&mut self, group: &GroupId, tenant: Uuid, key: Uuid) {
        let (clock, group_clock) = (self.scope(group).clock, self.group_clock);
        let g = self.group_mut(group);
        catch_up(&mut g.v, &mut g.held, group_clock);
        if let Some(t) = self.tenants.get_mut(&tenant) {
            catch_up(&mut t.v, &mut t.held, clock);
        }
        if let Some(k) = self.keys.get_mut(&key) {
            let clock = self.tenants.get(&k.tenant).map_or(0.0, |t| t.key_clock);
            catch_up(&mut k.v, &mut k.held, clock);
        }
    }

    /// Where a group starts, after a scan.
    fn group_level(&self) -> f64 {
        level(self.group_clock, self.group_low)
    }

    // ---- where a key is kept ------------------------------------------------

    /// Take `key` out of the set its seat names; its standing may change
    /// until [`PoolOrder::put`].
    fn lift(&mut self, id: Uuid) {
        let Some(k) = self.keys.get(&id) else {
            return;
        };
        let (seat, v) = (k.seat, Standing(k.v));
        match seat {
            Seat::Ready(head) => {
                self.owner_mut(id).ready.remove(&(v, head, id));
            }
            Seat::Idle => {
                self.owner_mut(id).idle.remove(&(v, id));
            }
            Seat::Out | Seat::Held => {}
        }
    }

    fn put(&mut self, id: Uuid) {
        let k = &self.keys[&id];
        let (seat, v) = (k.seat, Standing(k.v));
        match seat {
            Seat::Ready(head) => {
                self.owner_mut(id).ready.insert((v, head, id));
            }
            Seat::Idle => {
                self.owner_mut(id).idle.insert((v, id));
            }
            Seat::Out | Seat::Held => {}
        }
    }

    /// Give `key` the seat its waiting and running requests call for. An idle
    /// key stays idle.
    fn seat(&mut self, id: Uuid) {
        self.lift(id);
        let is_held = self.key_held(&id);
        let k = &self.keys[&id];
        let clock = self
            .tenant(&k.tenant)
            .expect("a key has a tenant")
            .key_clock;
        let k = self.key_mut(&id);
        catch_up(&mut k.v, &mut k.held, clock);
        k.seat = match k.waiting.first() {
            None if k.running == 0 && k.seat == Seat::Idle => Seat::Idle,
            None => Seat::Out,
            Some(_) if is_held => Seat::Held,
            Some(head) => Seat::Ready(*head),
        };
        if k.seat == Seat::Held {
            k.held.get_or_insert(clock);
        } else {
            k.held = None;
        }
        self.put(id);
    }

    // ---- forgetting ---------------------------------------------------------

    /// Forget `key` if nothing of it waits or runs: at or below its level it
    /// would be raised there on its return anyway. Above it, it is kept for
    /// its lead.
    fn forget_key(&mut self, id: Uuid) {
        let k = &self.keys[&id];
        if !k.waiting.is_empty() || k.running > 0 || k.seat == Seat::Idle {
            return;
        }
        let tenant = k.tenant;
        if k.v <= self.tenants[&tenant].key_level() {
            self.keys.remove(&id);
            self.tenant_mut(&tenant).keys -= 1;
            return;
        }
        self.key_mut(&id).seat = Seat::Idle;
        self.put(id);
        let t = self.tenant_mut(&tenant);
        if t.idle.len() > MAX_IDLE_KEYS_PER_TENANT {
            let (_, least) = t.idle.pop_first().expect("over the bound");
            t.keys -= 1;
            self.keys.remove(&least);
        }
    }

    /// The rules for keys and tenants, for all of them.
    pub(crate) fn forget_everyone_idle(&mut self) {
        for id in self.keys.keys().copied().collect::<Vec<_>>() {
            if self.keys.contains_key(&id) {
                self.forget_key(id);
            }
        }
        for id in self.tenants.keys().copied().collect::<Vec<_>>() {
            self.forget_tenant(id);
        }
        self.scan();
        self.forget_empty_groups();
    }

    /// Forget some of `tenant`'s idle keys that its key level has reached.
    fn forget_idle_keys(&mut self, tenant: Uuid) {
        let t = self.tenants.get_mut(&tenant).expect("its key was served");
        let level = Standing(t.key_level());
        for _ in 0..FORGET_PER_GRANT {
            if t.idle.first().is_none_or(|(v, _)| *v > level) {
                break;
            }
            let (_, key) = t.idle.pop_first().expect("just seen");
            t.keys -= 1;
            self.keys.remove(&key);
        }
    }

    /// The rule for keys, for a tenant, so tenants that have gone quiet, or
    /// were deleted, leave the pool. One with no other tenant in its scope
    /// has nobody to keep a lead over. Its idle keys go with it.
    fn forget_tenant(&mut self, id: Uuid) {
        let Some(t) = self.tenants.get(&id).filter(|t| t.is_quiet()) else {
            return;
        };
        let (v, group) = (t.v, t.group.clone());
        self.scan();
        if self.is_alone(&group) || v <= self.scope(&group).level() {
            self.drop_tenant(id);
            return;
        }
        let t = self.tenants.remove(&id).expect("just seen");
        self.quiet.insert(id, t);
        self.scope_mut(&group).quiet.insert((Standing(v), id));
        if self.quiet.len() > MAX_QUIET_TENANTS {
            let lead = |t: &Tenant| Standing(t.v - self.scope(&t.group).level());
            let mut by_lead: Vec<(Standing, u64, Uuid)> = self
                .quiet
                .iter()
                .map(|(id, t)| (lead(t), t.seq, *id))
                .collect();
            by_lead.sort();
            for (_, _, id) in by_lead.into_iter().take(QUIET_TENANT_EVICT_BATCH) {
                self.drop_tenant(id);
            }
        }
    }

    /// Whether the scope of `group`'s tenants has one tenant only.
    fn is_alone(&self, group: &GroupId) -> bool {
        match self.algorithm {
            FairshareAlgorithm::Weighted => self.tenants.len() + self.quiet.len() == 1,
            FairshareAlgorithm::Hierarchical => self.groups[group].tenants == 1,
        }
    }

    /// After a scan: forget the quiet tenants in `group`'s scope that their
    /// level has reached.
    fn forget_caught_up_tenants(&mut self, group: &GroupId) {
        let scope = self.scope(group);
        let level = Standing(scope.level());
        let reached = scope.quiet.iter().take_while(|(v, _)| *v <= level);
        // Listed first: the group goes with its last tenant.
        for id in reached.map(|(_, id)| *id).collect::<Vec<_>>() {
            self.drop_tenant(id);
        }
    }

    /// Housekeeping: reconsider every quiet tenant now. One ahead of its
    /// level goes once the tenants still being served have moved that past
    /// it, or once it is alone in its scope.
    pub(crate) fn forget_quiet_tenants(&mut self) {
        let mut quiet: Vec<Uuid> = self
            .tenants
            .iter()
            .filter(|(_, t)| t.is_quiet())
            .map(|(id, _)| *id)
            .collect();
        quiet.sort();
        for id in quiet {
            self.forget_tenant(id);
        }
        self.scan();
        let groups: Vec<GroupId> = self.groups.keys().cloned().collect();
        for group in &groups {
            if self.groups.contains_key(group) {
                self.forget_caught_up_tenants(group);
            }
            if self.groups.contains_key(group) && self.is_alone(group) {
                let last = self.scope(group).quiet.first().map(|(_, id)| *id);
                if let Some(id) = last {
                    self.drop_tenant(id);
                }
            }
        }
        self.forget_empty_groups();
    }

    /// Forget `tenant`, which is quiet, and its idle keys.
    fn drop_tenant(&mut self, id: Uuid) {
        let Some(t) = self.tenants.remove(&id).or_else(|| self.quiet.remove(&id)) else {
            return;
        };
        for (_, key) in &t.idle {
            self.keys.remove(key);
        }
        self.scope_mut(&t.group).quiet.remove(&(Standing(t.v), id));
        self.group_mut(&t.group).tenants -= 1;
        self.forget_group(&t.group);
    }

    /// Forget `group` once no tenant of it is left and the level has reached
    /// it. After a scan.
    fn forget_group(&mut self, group: &GroupId) {
        let level = self.group_level();
        if self
            .groups
            .get(group)
            .is_some_and(|g| g.tenants == 0 && g.v <= level)
        {
            self.groups.remove(group);
        }
    }

    fn forget_empty_groups(&mut self) {
        let level = self.group_level();
        self.groups.retain(|_, g| g.tenants > 0 || g.v > level);
    }

    /// `tenant` has a request again: it is no longer one of the quiet ones.
    fn wake(&mut self, id: Uuid) {
        if let Some(t) = self.quiet.remove(&id) {
            self.scope_mut(&t.group).quiet.remove(&(Standing(t.v), id));
            self.tenants.insert(id, t);
        }
    }

    // ---- lookups ------------------------------------------------------------

    pub(crate) fn ledger(&self) -> u64 {
        self.ledger
    }

    /// Requests waiting.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting
    }

    /// Keys with a request waiting.
    pub(crate) fn waiting_keys(&self) -> usize {
        let waiting = |k: &&Key| !k.waiting.is_empty();
        self.keys.values().filter(waiting).count()
    }

    /// The oldest request of `key` that waits.
    pub(crate) fn head(&self, key: &Uuid) -> Option<Place> {
        self.keys.get(key)?.waiting.first().copied()
    }

    /// The clock of the groups, and the weighted algorithm's one of tenants.
    pub(crate) fn clocks(&self) -> [f64; 2] {
        [self.group_clock, self.all.clock]
    }

    /// Where a group stands, with the clock of its tenants, and where a
    /// tenant or key does: with the raises that are put off for one held.
    pub(crate) fn group_at(&self, g: &Group) -> [f64; 2] {
        [caught_up(g.v, g.held, self.group_clock), g.scope.clock]
    }

    pub(crate) fn tenant_at(&self, t: &Tenant) -> f64 {
        caught_up(t.v, t.held, self.scope(&t.group).clock)
    }

    pub(crate) fn key_at(&self, k: &Key) -> f64 {
        let clock = self.tenant(&k.tenant).map_or(0.0, |t| t.key_clock);
        caught_up(k.v, k.held, clock)
    }

    /// `tenant`'s record, quiet or not.
    pub(crate) fn tenant(&self, id: &Uuid) -> Option<&Tenant> {
        self.tenants.get(id).or_else(|| self.quiet.get(id))
    }

    fn scope(&self, group: &GroupId) -> &Scope {
        match self.algorithm {
            FairshareAlgorithm::Weighted => &self.all,
            FairshareAlgorithm::Hierarchical => &self.groups[group].scope,
        }
    }

    fn scope_mut(&mut self, group: &GroupId) -> &mut Scope {
        match self.algorithm {
            FairshareAlgorithm::Weighted => &mut self.all,
            FairshareAlgorithm::Hierarchical => &mut self.group_mut(group).scope,
        }
    }

    fn group_mut(&mut self, id: &GroupId) -> &mut Group {
        self.groups.get_mut(id).expect("a tenant's group is kept")
    }

    fn tenant_mut(&mut self, id: &Uuid) -> &mut Tenant {
        self.tenants.get_mut(id).expect("a tenant in use is kept")
    }

    fn key_mut(&mut self, id: &Uuid) -> &mut Key {
        self.keys.get_mut(id).expect("a key in use is kept")
    }

    /// The tenant that owns `key`, quiet or not.
    fn owner_mut(&mut self, key: Uuid) -> &mut Tenant {
        let id = self.keys[&key].tenant;
        match self.tenants.get_mut(&id) {
            Some(t) => t,
            None => self.quiet.get_mut(&id).expect("a key has a tenant"),
        }
    }
}

/// `items` with the weight `of` gives each, for [`slot_caps`].
fn weighted<K: Clone, T>(items: &[(K, &T)], of: impl Fn(&T) -> i64) -> Vec<(K, i64)> {
    items
        .iter()
        .map(|(id, item)| (id.clone(), of(item)))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
