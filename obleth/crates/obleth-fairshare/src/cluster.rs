//! One order for every gateway of a cluster: who waits where, who goes next,
//! and who holds which slot.
//!
//! [`ClusterOrder`] is the shared state with one method per script of the
//! Redis backend, which does the same step by step; the two are compared
//! call by call against a real Redis. Time is an argument, in ms, and
//! nothing depends on a map's iteration order.
//!
//! # How a slot is given
//! Every waiting request has a place in its pool's [`PoolOrder`]. Whatever
//! frees a slot serves the next request in the same step. If that waits at
//! the gateway that called, the grant is in the reply. If not, the slot
//! becomes an offer: counted and billed already, and collected by the next
//! call of that gateway, which is poked to make one. An offer nobody
//! collects within [`OFFER_MS`] is taken back and its bill undone.
//!
//! # Lines and epochs
//! A gateway's places count while they name its current line. A gateway that
//! let an offer lapse, or cannot be reached, gets a new line, so all it had
//! waiting stops counting at once; it reads the new number in the next reply
//! and brings its requests again, with their age. What is left of an old
//! line is swept a little at a time.
//!
//! Every call names the gateway's epoch. After any doubt whether a call was
//! applied the gateway reports what it runs under a higher one
//! ([`ClusterOrder::reconcile`]), and calls of an older one are refused.
//!
//! # Models set aside
//! A model whose requests are more than the backend can keep in order is set
//! aside for a while by a gateway that finds so ([`ClusterOrder::poll`]): its
//! requests join no line, those that wait in one are served there or taken
//! away by their gateways, and every reply names it. Each gateway then makes
//! claims for that model as it would without an order, and all other models
//! keep theirs. Both count the same slots. What they share is the global
//! ceiling: while claims wait there they have their turn after the pools of
//! the order that do ([`ClusterOrder::claims_turn`]), since what ends in the
//! order would otherwise never come to them.
//!
//! # Gateways without an order
//! While a gateway that does not take part is live, every call is refused
//! ([`OrderRefusal::OldGateway`]) and all of them make claims as before. The
//! same goes for gateways that disagree on the algorithm. When they are gone
//! the first call wipes what is left of the order.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use obleth_config::FairshareAlgorithm;
use uuid::Uuid;

use crate::order::{Charged, Member, OrderSeed, Place, PoolOrder};
#[cfg(test)]
use crate::order::{SeedGroup, SeedKey, SeedTenant};
use crate::shared::{
    held_field, hold_owner, key_field, pool_field, requests_field, tenant_field, PoolHoldings,
    SlotHold, GLOBAL_FIELD,
};
use crate::PoolKey;

/// How long an offer waits to be collected: longer than a gateway takes to
/// poll, so that a lost poke is no lapse.
pub const OFFER_MS: u64 = 250;
/// A gateway that called this recently may have offers although nobody
/// listens for its pokes: its polls collect them.
pub const SEEN_MS: u64 = 300;
/// Offers that lapse within this of each other count as strikes in a row.
const STRIKE_MS: u64 = 10_000;
/// The longest a gateway is asked to wait before it lines up again.
const MAX_MUTE_MS: u64 = 4_000;
/// Slots given in one call; what is left is done by the next one. This and the
/// next three keep Redis from being busy for long with one script.
const GRANTS_PER_CALL: usize = 8;
/// Places of old lines dropped at the head of the queues in one call, and
/// swept away.
const DROPS_PER_CALL: usize = 16;
const SWEEP_PER_CALL: usize = 16;
/// Held slots and offers that ran out, looked at in one call.
const EXPIRED_PER_CALL: usize = 16;
/// Counts changed by gateways that claim, taken in by one call.
const OUTSIDE_PER_CALL: usize = 200;
/// The most changes by gateways that claim that are noted for the order. If
/// nobody looks for so long, it starts anew.
const OUTSIDE_MOST: usize = 1_000;
/// Finished sessions forgotten in one call.
const FORGET_FINISHED_PER_CALL: usize = 64;
/// Turns pools take in one round while the global ceiling is what holds them.
const CEILING_TURNS: usize = 32;
/// Rounds of serving in one call: taking back a gateway's offers while
/// serving one pool frees slots of others.
const ROUNDS: usize = 4;
/// How long a claim refused at the global ceiling counts as waiting there. It
/// is made again well within that.
pub(crate) const CLAIM_WAITS_MS: u64 = 1_000;
/// As a pool's going rate on one gateway.
const RATE_DECAY: f64 = 0.995;
/// How long the rate of a pool nobody uses is kept.
const PRICE_TTL_MS: u64 = 600_000;
/// Pools one heartbeat looks after, and with how many quiet tenants together;
/// the next heartbeat goes on with the next.
const POOLS_PER_BEAT: usize = 32;
const QUIET_PER_BEAT: usize = 512;

/// The name under which all models are set aside.
pub const ALL_ASIDE: &str = "*";

/// The name under which the model of `pool` is set aside: its interactive
/// pool's.
pub fn aside_name(pool: &str) -> String {
    match pool.strip_prefix("b:") {
        Some(model) => format!("m:{model}"),
        None => pool.to_string(),
    }
}

/// Who calls.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderCaller {
    pub gateway: String,
    pub algorithm: FairshareAlgorithm,
    pub epoch: u64,
}

/// A pool's limits, cluster-wide, as its gateways are configured.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderConfig {
    /// The slots of the pool: the model's, or background work's share.
    pub cap: usize,
    /// The slots of the model.
    pub model_cap: usize,
    /// The slots kept for background work while it waits.
    pub floor: usize,
    /// The global ceiling, and background work's share of it.
    pub global_cap: usize,
    pub global_share: usize,
}

/// A request that joins the line.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderWaiter {
    /// The gateway's own number for it, never used twice.
    pub id: u64,
    /// The line it stood in before, 0 for none: it keeps its place if that
    /// is still known.
    pub line: u64,
    /// How long ago it arrived.
    pub age_ms: u64,
    pub cost: f64,
    pub slots: usize,
    pub group: String,
    pub group_weight: i64,
    pub tenant: Uuid,
    pub tenant_weight: i64,
    /// 0 for none, as for the key.
    pub tenant_cap: usize,
    pub key: Uuid,
    pub key_weight: i64,
    pub key_cap: usize,
    /// The slot held for its session, if one is ([`SlotHold::id`]).
    pub hold: Option<String>,
}

/// A request that has ended, or a grant nobody had use for.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderRelease {
    pub pool: String,
    pub tenant: Uuid,
    pub key: Uuid,
    pub slots: usize,
    pub charged: Charged,
    pub end: OrderEnd,
    /// Keep the slot for the session's next step, if it may be held.
    pub hold: Option<SlotHold>,
}

/// Everything a gateway has to say, in one call: whose callers have gone,
/// what ended there, and who came. It is taken in that order, each as by a
/// call of its own ([`ClusterOrder::leave`], [`ClusterOrder::release`],
/// [`ClusterOrder::arrive`]), and what has room is served once, at the end.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderExchange {
    pub gone: Vec<u64>,
    pub ended: Vec<OrderRelease>,
    /// By pool, each once.
    pub arrived: Vec<OrderArrivals>,
}

/// Requests of one pool that join the line.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderArrivals {
    pub pool: String,
    pub config: OrderConfig,
    pub waiters: Vec<OrderWaiter>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderEnd {
    /// Billed for the time it held its slots. `cost` is the estimate of the
    /// request that ran, which need not be the one the slot was given for.
    Settle { held_ms: f64, cost: f64 },
    /// Left as billed.
    Pardon { held_ms: f64 },
    /// Nothing ran: the bill is undone.
    Undo,
}

/// A slot for the request `id` of the gateway that gets this.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderGrant {
    pub id: u64,
    pub pool: String,
    pub tenant: Uuid,
    pub key: Uuid,
    pub slots: usize,
    pub charged: Charged,
}

/// A pool after a call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderCounts {
    pub pool: String,
    pub slots: usize,
    pub waiting: usize,
    pub waiting_keys: usize,
    /// How long requests held their slots together, and how many they were,
    /// both fading with each that ends.
    pub hold_ms: f64,
    pub holds: f64,
}

/// What became of offers and lines in one call, whoever's they were. For the
/// metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderTally {
    /// Offers their gateway has collected.
    pub taken: u64,
    /// Offers taken back because their gateway let one of them run out.
    pub lapsed: u64,
    /// Offers taken back for another reason: their caller has gone, or their
    /// gateway starts over or is not there any more.
    pub refunded: u64,
    /// Lines ended by others than their gateway: it let an offer lapse, could
    /// not be reached, or is not live any more.
    pub voided: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderReply {
    /// The gateway's line now. Requests that joined another have to again.
    pub line: u64,
    /// How long to wait before they do.
    pub mute_ms: u64,
    /// Something is left to do: poll again right away.
    pub more: bool,
    /// The cluster's time.
    pub now: u64,
    /// The number of the latest offer. This call has collected all up to it
    /// that were for the caller, whatever pokes are still on their way.
    pub turn: u64,
    /// Requests running in all pools together.
    pub global: usize,
    pub grants: Vec<OrderGrant>,
    /// The pools the call may have changed.
    pub pools: Vec<OrderCounts>,
    /// A seed's answer: the pool's ledger, and whether it took the seed.
    pub seeded: Option<(u64, bool)>,
    /// The models set aside, by [`aside_name`], and for how many ms still.
    pub aside: Vec<(String, u64)>,
    pub tally: OrderTally,
    /// How long the backend worked on it, in µs, if it says.
    pub script_us: u64,
}

/// Why nothing was done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderRefusal {
    /// The gateway's heartbeat has expired.
    NotLive,
    /// A gateway that takes no part in the order is live.
    OldGateway,
    /// The epoch is not the gateway's current one: it has to report first.
    StartOver,
}

pub type OrderAnswer = Result<OrderReply, OrderRefusal>;

/// The answer to a heartbeat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderLive {
    pub live: usize,
    /// Every live gateway takes part in the order.
    pub ordered: bool,
    pub tally: OrderTally,
    /// As [`OrderReply::script_us`].
    pub script_us: u64,
}

/// What a pool's order knows, for a page or to go on without the cluster.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderUsage {
    pub now: u64,
    /// The pool as a whole. Held slots and those on offer count as taken.
    pub counts: OrderCounts,
    /// The requests in its slots: as many, but for background work, of which
    /// one may take several.
    pub requests: usize,
    pub ledger: u64,
    pub group_clock: f64,
    /// The weighted algorithm's one clock of tenants.
    pub clock: f64,
    /// Cost per slot-ms is the first over the second.
    pub rate: [f64; 2],
    pub groups: Vec<GroupUsage>,
    pub tenants: Vec<TenantUsage>,
    pub keys: Vec<KeyUsage>,
}

impl OrderUsage {
    /// The answer for more tenants and keys of the same pool.
    pub(crate) fn add(&mut self, more: OrderUsage) {
        for g in more.groups {
            if !self.groups.iter().any(|known| known.name == g.name) {
                self.groups.push(g);
            }
        }
        self.tenants.extend(more.tenants);
        self.keys.extend(more.keys);
    }
}

/// `standing` times `weight` is the service a group, tenant or key counts as
/// having had.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupUsage {
    pub name: String,
    pub weight: i64,
    pub standing: f64,
    /// The clock of its tenants.
    pub clock: f64,
    pub waiting: usize,
    pub running: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TenantUsage {
    pub id: Uuid,
    pub group: String,
    pub weight: i64,
    pub standing: f64,
    pub key_clock: f64,
    pub waiting: usize,
    pub running: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyUsage {
    pub id: Uuid,
    pub tenant: Uuid,
    pub weight: i64,
    pub standing: f64,
    pub waiting: usize,
    pub running: usize,
}

/// Slots taken by limit: together, and by whom they are held, which is a
/// gateway, a session's hold or an offer. The totals are always the sum.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    totals: HashMap<String, usize>,
    held: HashMap<String, HashMap<String, usize>>,
}

fn change(counts: &mut HashMap<String, usize>, field: &str, n: isize) {
    let count = counts.entry(field.to_string()).or_insert(0);
    *count = count.saturating_add_signed(n);
    if *count == 0 {
        counts.remove(field);
    }
}

impl Counts {
    pub(crate) fn add(&mut self, owner: &str, field: &str, n: isize) {
        self.assign(owner, field, n);
        change(&mut self.totals, field, n);
    }

    /// Change what `owner` holds and not the total.
    fn assign(&mut self, owner: &str, field: &str, n: isize) {
        let held = self.held.entry(owner.to_string()).or_default();
        change(held, field, n);
        if held.is_empty() {
            self.held.remove(owner);
        }
    }

    pub(crate) fn total(&self, field: &str) -> usize {
        self.totals.get(field).copied().unwrap_or(0)
    }

    pub(crate) fn held(&self, owner: &str, field: &str) -> usize {
        let held = self.held.get(owner).and_then(|h| h.get(field));
        held.copied().unwrap_or(0)
    }

    /// Free up to `n` of what `owner` holds.
    fn free(&mut self, owner: &str, field: &str, n: usize) {
        let n = n.min(self.held(owner, field));
        if n > 0 {
            self.add(owner, field, -(n as isize));
        }
    }

    /// Free everything `owner` holds.
    pub(crate) fn reclaim(&mut self, owner: &str) -> Vec<(String, usize)> {
        let held = self.held.remove(owner).unwrap_or_default();
        for (field, n) in &held {
            change(&mut self.totals, field, -(*n as isize));
        }
        held.into_iter().collect()
    }

    /// Move everything `from` holds to `to`, apart from the count of held
    /// slots, which is dropped.
    pub(crate) fn take_over(&mut self, from: &str, to: &str) {
        for (field, n) in self.reclaim(from) {
            if !field.starts_with("h|") {
                self.add(to, &field, n as isize);
            }
        }
    }
}

/// What a request takes: the counts of the slots it holds.
fn taken(pool: &str, tenant: &Uuid, key: &Uuid, slots: usize) -> Vec<(String, usize)> {
    let mut fields = vec![
        (GLOBAL_FIELD.to_string(), 1),
        (pool_field(pool), slots),
        (tenant_field(pool, tenant), 1),
        (key_field(pool, key), 1),
    ];
    if is_background(pool) {
        fields.push((requests_field(pool), 1));
    }
    fields
}

fn is_background(pool: &str) -> bool {
    PoolKey::from_slot_id(pool).is_some_and(|k| k.is_background())
}

fn sibling(pool: &str) -> Option<String> {
    PoolKey::from_slot_id(pool)?.sibling().map(|k| k.slot_id())
}

fn push_new(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|known| known == item) {
        list.push(item.to_string());
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Line {
    epoch: u64,
    line: u64,
    seen: u64,
    /// Offers that lapsed in a row, when the last did, and until when the
    /// gateway should not line up again.
    strikes: u32,
    struck: u64,
    until: u64,
}

impl Line {
    /// How long the gateway is asked to wait. No longer than it ever is, or
    /// the clock went back since.
    fn mute_ms(&self, now: u64) -> u64 {
        let left = self.until.saturating_sub(now);
        if left > MAX_MUTE_MS {
            return 0;
        }
        left
    }
}

/// A request's place as its gateway knows it: its line and its own number.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ticket {
    gateway: String,
    line: u64,
    id: u64,
}

#[derive(Debug, Clone)]
struct Waiting {
    pool: String,
    key: Uuid,
    place: Place,
    cost: f64,
    slots: usize,
    hold: Option<String>,
}

#[derive(Debug, Clone)]
struct Offer {
    /// Offers are collected, and taken back, in the order they were made.
    turn: u64,
    grant: OrderGrant,
}

struct PoolState {
    order: PoolOrder,
    config: OrderConfig,
    /// Requests that ever waited: of two that arrived in the same ms the one
    /// that was here first goes first.
    arrivals: u64,
    seeded: bool,
    tickets: HashMap<u64, Ticket>,
}

/// What requests cost and how long they hold their slots, fading with each
/// that ends.
#[derive(Debug, Clone, Default, PartialEq)]
struct Price {
    cost: f64,
    slot_ms: f64,
    hold_ms: f64,
    holds: f64,
    at: u64,
}

/// What a pool may fill now, and whether a request too big for the room may
/// have the pool to itself.
struct Room {
    slots: usize,
    alone: bool,
    used: usize,
}

impl Room {
    fn fits(&self, slots: usize) -> bool {
        self.used + slots <= self.slots || (self.alone && self.used == 0 && self.slots > 0)
    }
}

/// One call on its way.
struct Call {
    gateway: Option<String>,
    now: u64,
    /// Requests that ran in all pools before it.
    running: usize,
    grants: Vec<OrderGrant>,
    /// Gateways with a new offer.
    pokes: BTreeMap<String, u64>,
    /// Pools where something changed that may let another request go.
    touched: Vec<String>,
    /// The pools the reply tells of.
    told: Vec<String>,
    grants_left: usize,
    drops_left: usize,
    more: bool,
    /// A pool was kept from a slot since it is for a claim.
    held_back: bool,
    seeded: Option<(u64, bool)>,
    tally: OrderTally,
}

impl Call {
    fn new(gateway: Option<&str>, now: u64, running: usize) -> Self {
        Call {
            gateway: gateway.map(str::to_string),
            now,
            running,
            grants: Vec::new(),
            pokes: BTreeMap::new(),
            touched: Vec::new(),
            told: Vec::new(),
            grants_left: GRANTS_PER_CALL,
            drops_left: DROPS_PER_CALL,
            more: false,
            held_back: false,
            seeded: None,
            tally: OrderTally::default(),
        }
    }

    fn touch(&mut self, pool: &str) {
        push_new(&mut self.touched, pool);
    }

    fn is_by(&self, gateway: &str) -> bool {
        self.gateway.as_deref() == Some(gateway)
    }
}

/// The state every gateway shares (see the module's text).
#[derive(Default)]
pub struct ClusterOrder {
    pub(crate) counts: Counts,
    /// Until when each gateway is live, and those among them that take part
    /// in an order, with its algorithm.
    replicas: HashMap<String, u64>,
    ordering: HashMap<String, (FairshareAlgorithm, u64)>,
    /// Gateways that hear their pokes.
    listening: HashSet<String>,
    algorithm: Option<FairshareAlgorithm>,
    /// A gateway that takes no part was seen since the last wipe.
    mixed: bool,
    lines: HashMap<String, Line>,
    /// The last number given to a line or an offer.
    turns: u64,
    last_ledger: u64,
    pools: BTreeMap<String, PoolState>,
    waits: HashMap<(String, u64), BTreeMap<u64, Waiting>>,
    /// Lines whose places are still to be swept.
    voided: VecDeque<(String, u64)>,
    offers: HashMap<String, BTreeMap<u64, Offer>>,
    /// Until when slots are held, for sessions by [`SlotHold::id`] and for
    /// offers by [`offer_id`].
    pub(crate) holds: HashMap<String, u64>,
    /// Which waiting request a session's held slot is for.
    hold_tickets: HashMap<String, Ticket>,
    recent: HashMap<String, u64>,
    chain: HashMap<String, u32>,
    /// Until when no slot is held in a pool.
    starving: HashMap<String, u64>,
    /// Pools held back only by the global ceiling, in turn: interactive
    /// ones, which go first, and background ones.
    at_ceiling: [Vec<String>; 2],
    /// Background pools that wait for work elsewhere to end: with fewer
    /// requests running than this, and no interactive pool at the ceiling,
    /// each has room again.
    behind_others: Vec<(String, usize)>,
    /// The last pool a heartbeat looked after.
    beat_at: String,
    /// Pools left to serve when a call had done its share.
    due: Vec<String>,
    prices: HashMap<String, Price>,
    /// Counts of tenants and keys that gateways changed which claim their
    /// slots still, or again, since an order call last looked.
    outside: BTreeSet<String>,
    /// There were more than are noted: none are any more.
    outside_too_many: bool,
    /// The models set aside, by [`aside_name`], and until when.
    aside: Vec<(String, u64)>,
    /// Until when a claim waits below the global ceiling, and how many slots
    /// went to interactive requests in line since one had its turn there.
    pub(crate) claims_wait: u64,
    pub(crate) claims_passed: usize,
    /// A slot is free that a claim may be waiting for: the pool to wake.
    wake_claims: Option<String>,
    /// Gateways to poke since [`ClusterOrder::take_pokes`], and the number of
    /// their latest offer.
    pokes: BTreeMap<String, u64>,
    /// Every request that got a slot, in the order that was decided.
    #[cfg(test)]
    served: Vec<(String, u64)>,
    #[cfg(test)]
    lapses: usize,
    /// Slots that went straight to a session's next step.
    #[cfg(test)]
    passed_on: usize,
}

fn offer_id(gateway: &str, id: u64) -> String {
    format!("offer:{gateway}|{id}")
}

impl ClusterOrder {
    // ---- one method per script ----------------------------------------------

    /// Requests of one pool join the line, or are served at once.
    pub fn arrive(
        &mut self,
        by: &OrderCaller,
        now: u64,
        pool: &str,
        config: &OrderConfig,
        waiters: &[OrderWaiter],
    ) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        self.take_in(by, pool, config, waiters, &mut call);
        Ok(self.end(call))
    }

    /// A request ended, or a grant found nobody.
    pub fn release(&mut self, by: &OrderCaller, now: u64, r: &OrderRelease) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        self.take_back_slot(by, r, &mut call);
        Ok(self.end(call))
    }

    /// The callers of these requests have gone.
    pub fn leave(&mut self, by: &OrderCaller, now: u64, ids: &[u64]) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        self.let_go(by, ids, &mut call);
        Ok(self.end(call))
    }

    /// All of that in one call, for a gateway that has several things to say.
    pub fn exchange(&mut self, by: &OrderCaller, now: u64, all: &OrderExchange) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        self.let_go(by, &all.gone, &mut call);
        for r in &all.ended {
            self.take_back_slot(by, r, &mut call);
        }
        for a in &all.arrived {
            self.take_in(by, &a.pool, &a.config, &a.waiters, &mut call);
        }
        Ok(self.end(call))
    }

    /// Collect what is on offer. `configs` are pools whose limits changed;
    /// in the pools named by `starving` a request has waited too long to go
    /// on yielding to held slots, for as long as `starving_ms`. The models in
    /// `aside` are set aside for so many ms at least.
    pub fn poll(
        &mut self,
        by: &OrderCaller,
        now: u64,
        configs: &[(String, OrderConfig)],
        starving: &[String],
        starving_ms: u64,
        aside: &[(String, u64)],
    ) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        for (name, ms) in aside {
            self.set_aside(name, now + ms, &mut call);
        }
        for (pool, config) in configs {
            if let Some(p) = self.pools.get_mut(pool) {
                p.config = config.clone();
                call.touch(pool);
            }
        }
        for pool in starving {
            if !self.pools.contains_key(pool) {
                continue;
            }
            call.touch(pool);
            self.starving.insert(pool.clone(), now + starving_ms);
            for id in self.held_in(pool) {
                self.free_hold(&id, &mut call);
            }
        }
        Ok(self.end(call))
    }

    /// The gateway starts over under a higher epoch: what it holds is what
    /// it reports, and nothing of it is in line or on offer. With `sole` and
    /// no other gateway live, the order is over; the line is then 0.
    pub fn reconcile(
        &mut self,
        by: &OrderCaller,
        now: u64,
        holdings: &[PoolHoldings],
        sole: bool,
    ) -> OrderAnswer {
        self.enter(by, now)?;
        let known = self.lines.get(&by.gateway);
        if known.is_some_and(|l| by.epoch <= l.epoch) {
            return Err(OrderRefusal::StartOver);
        }
        let mut call = Call::new(Some(&by.gateway), now, self.counts.total(GLOBAL_FIELD));
        self.expire(&mut call);
        self.void(&by.gateway, false, &mut call);
        self.replace_holdings(&by.gateway, reported(holdings), &mut call);
        if sole && self.live(now) == 1 {
            self.wipe();
            let global = self.counts.total(GLOBAL_FIELD);
            return Ok(OrderReply {
                now,
                turn: self.turns,
                global,
                tally: call.tally,
                ..OrderReply::default()
            });
        }
        let line = self.lines.get_mut(&by.gateway).expect("voided just now");
        line.epoch = by.epoch;
        line.seen = now;
        Ok(self.end(call))
    }

    /// Start a pool's ledger from what one gateway knew. Only the first seed
    /// of a ledger counts.
    pub fn seed(
        &mut self,
        by: &OrderCaller,
        now: u64,
        pool: &str,
        config: &OrderConfig,
        seed: &OrderSeed,
    ) -> OrderAnswer {
        let mut call = self.begin(by, now)?;
        call.touch(pool);
        self.pool_mut(pool, by.algorithm, now).config = config.clone();
        let counts = &self.counts;
        let p = self.pools.get_mut(pool).expect("just made");
        let taken = !p.seeded;
        if taken {
            p.seeded = true;
            p.order.seed(seed, &|id, tenant| {
                counts.total(&if tenant {
                    tenant_field(pool, id)
                } else {
                    key_field(pool, id)
                })
            });
        }
        call.seeded = Some((p.order.ledger(), taken));
        Ok(self.end(call))
    }

    /// What the pool's order knows of these tenants, their groups and these
    /// keys. Changes nothing.
    pub fn usage(&self, now: u64, pool: &str, tenants: &[Uuid], keys: &[Uuid]) -> OrderUsage {
        let price = self.prices.get(pool).cloned().unwrap_or_default();
        let requests = match is_background(pool) {
            true => requests_field(pool),
            false => pool_field(pool),
        };
        let mut usage = OrderUsage {
            now,
            counts: self.counts_of(pool),
            requests: self.counts.total(&requests),
            rate: [price.cost, price.slot_ms],
            ..OrderUsage::default()
        };
        let Some(order) = self.pools.get(pool).map(|p| &p.order) else {
            return usage;
        };
        usage.ledger = order.ledger();
        [usage.group_clock, usage.clock] = order.clocks();
        for id in tenants {
            let Some(t) = order.tenant(id) else {
                continue;
            };
            usage.tenants.push(TenantUsage {
                id: *id,
                group: t.group.to_string(),
                weight: t.weight,
                standing: order.tenant_at(t),
                key_clock: t.key_clock,
                waiting: t.waiting,
                running: t.running,
            });
            if usage.groups.iter().any(|g| *g.name == *t.group) {
                continue;
            }
            let g = &order.groups[&t.group];
            let [standing, clock] = order.group_at(g);
            usage.groups.push(GroupUsage {
                name: t.group.to_string(),
                weight: g.weight,
                standing,
                clock,
                waiting: g.waiting,
                running: g.running,
            });
        }
        for id in keys {
            if let Some(k) = order.keys.get(id) {
                usage.keys.push(KeyUsage {
                    id: *id,
                    tenant: k.tenant,
                    weight: k.weight,
                    standing: order.key_at(k),
                    waiting: k.waiting(),
                    running: k.running,
                });
            }
        }
        usage
    }

    /// `gateway` is live for `ttl_ms` more. Those that are no longer lose
    /// their lines, and their slots are freed. The housekeeping is done here.
    pub fn heartbeat(
        &mut self,
        gateway: &str,
        algorithm: FairshareAlgorithm,
        now: u64,
        ttl_ms: u64,
    ) -> OrderLive {
        let until = now + ttl_ms;
        self.replicas.insert(gateway.to_string(), until);
        self.ordering
            .insert(gateway.to_string(), (algorithm, until));
        self.beat(algorithm, now)
    }

    /// `gateway` is gone for good: what an expired heartbeat would do.
    pub fn deregister(&mut self, gateway: &str, algorithm: FairshareAlgorithm, now: u64) {
        self.replicas.insert(gateway.to_string(), 0);
        self.ordering.insert(gateway.to_string(), (algorithm, 0));
        self.beat(algorithm, now);
    }

    /// `gateway` stays live and takes no part any more. The others hear of it
    /// with their next call.
    pub fn step_out(&mut self, gateway: &str) {
        self.ordering.remove(gateway);
    }

    /// The heartbeat of a gateway that takes no part. It knows nothing of
    /// the order: slots of the dead, and those held too long, are freed and
    /// nobody is served.
    pub fn old_heartbeat(&mut self, gateway: &str, now: u64, ttl_ms: u64) -> usize {
        self.replicas.insert(gateway.to_string(), now + ttl_ms);
        self.old_beat(now);
        self.live(now)
    }

    /// How many gateways are live and whether all of them take part, as a
    /// heartbeat would say.
    #[cfg(test)]
    pub(crate) fn fleet(&self, now: u64) -> (usize, bool) {
        let part = self.ordering.values().filter(|(_, until)| *until > now);
        let live = self.live(now);
        (live, part.count() >= live)
    }

    /// A gateway that takes no part shuts down: `REPLICA_DEREGISTER`.
    #[cfg(test)]
    pub(crate) fn old_farewell(&mut self, gateway: &str) {
        self.forget_gateway(gateway);
        self.counts.reclaim(gateway);
    }

    /// Gateways with an offer they have not been told of, and its number (see
    /// [`OrderReply::turn`]). Redis pokes them.
    pub fn take_pokes(&mut self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.pokes).into_iter().collect()
    }

    /// Whether `gateway` hears its pokes.
    pub fn set_listening(&mut self, gateway: &str, listens: bool) {
        if listens {
            self.listening.insert(gateway.to_string());
        } else {
            self.listening.remove(gateway);
        }
    }

    // ---- models set aside ---------------------------------------------------

    fn set_aside(&mut self, name: &str, until: u64, call: &mut Call) {
        match self.aside.iter_mut().find(|(known, _)| known == name) {
            Some((_, at)) => *at = until.max(*at),
            None => self.aside.push((name.to_string(), until)),
        }
        // What is left of its order goes as soon as nobody waits there. Those
        // of all models are looked at some at a time, by the heartbeats.
        for pool in [Some(name.to_string()), sibling(name)]
            .into_iter()
            .flatten()
        {
            if self.pools.contains_key(&pool) {
                call.touch(&pool);
            }
        }
    }

    fn is_aside(&self, pool: &str) -> bool {
        !self.aside.is_empty() && {
            let name = aside_name(pool);
            let set = |(known, _): &(String, u64)| *known == name || known == ALL_ASIDE;
            self.aside.iter().any(set)
        }
    }

    /// Whether a claim for a model set aside waits below the global ceiling.
    fn claims_wait(&self, now: u64) -> bool {
        !self.aside.is_empty() && self.claims_wait > now
    }

    /// Whether the next slot below the global ceiling is for a claim and not
    /// for `pool`: every other pool that waits there has had one since, and
    /// so has this.
    fn claims_turn(&self, pool: &str, now: u64) -> bool {
        let others = self.at_ceiling[0].iter().filter(|p| *p != pool);
        self.claims_wait(now) && self.claims_passed > others.count()
    }

    /// The global ceiling as it is for `pool` now.
    fn ceiling_of(&self, pool: &str, now: u64) -> usize {
        let ceiling = self.pools[pool].config.global_cap;
        ceiling.saturating_sub(usize::from(self.claims_turn(pool, now)))
    }

    /// An interactive request in line got a slot that a claim could have had.
    fn pass_claims(&mut self, pool: &str, now: u64) {
        if !is_background(pool) && self.claims_wait(now) {
            self.claims_passed += 1;
        }
    }

    /// Set a model aside, or all, though no gateway has asked for it.
    #[cfg(test)]
    pub(crate) fn put_aside(&mut self, name: &str, until: u64) {
        self.set_aside(name, until, &mut Call::new(None, 0, 0));
    }

    /// Whether any model is set aside. For tests.
    #[doc(hidden)]
    pub fn sets_aside(&self) -> bool {
        !self.aside.is_empty()
    }

    /// The pool in which claims are to be woken, as a slot below the global
    /// ceiling may be for one. Redis publishes it.
    #[doc(hidden)]
    pub fn take_wake(&mut self) -> Option<String> {
        self.wake_claims.take()
    }

    // ---- the frame of a call ------------------------------------------------

    fn is_live(&self, gateway: &str, now: u64) -> bool {
        self.replicas.get(gateway).is_some_and(|until| *until > now)
    }

    fn live(&self, now: u64) -> usize {
        self.replicas.values().filter(|until| **until > now).count()
    }

    /// Whether every live gateway orders by `algorithm`. If not, that is
    /// noted; if so, what an order of others left behind is wiped.
    fn all_take_part(&mut self, algorithm: FairshareAlgorithm, now: u64) -> bool {
        let part = |(by, until): &&(FairshareAlgorithm, u64)| *by == algorithm && *until > now;
        if self.live(now) > self.ordering.values().filter(part).count() {
            self.mixed = true;
            return false;
        }
        if self.mixed || self.algorithm.is_some_and(|a| a != algorithm) {
            self.wipe();
        }
        self.algorithm = Some(algorithm);
        true
    }

    fn enter(&mut self, by: &OrderCaller, now: u64) -> Result<(), OrderRefusal> {
        if !self.is_live(&by.gateway, now) {
            return Err(OrderRefusal::NotLive);
        }
        if !self.all_take_part(by.algorithm, now) {
            return Err(OrderRefusal::OldGateway);
        }
        self.aside.retain(|(_, until)| *until > now);
        Ok(())
    }

    fn begin(&mut self, by: &OrderCaller, now: u64) -> Result<Call, OrderRefusal> {
        self.enter(by, now)?;
        match self.lines.get_mut(&by.gateway) {
            Some(line) if line.epoch == by.epoch => line.seen = now,
            _ => return Err(OrderRefusal::StartOver),
        }
        let mut call = Call::new(Some(&by.gateway), now, self.counts.total(GLOBAL_FIELD));
        self.expire(&mut call);
        Ok(call)
    }

    /// Collect what is on offer to the caller, serve what has room, and
    /// answer.
    fn end(&mut self, mut call: Call) -> OrderReply {
        self.sweep(&mut call);
        if let Some(gateway) = call.gateway.clone() {
            self.collect(&gateway, &mut call);
        }
        for _ in 0..ROUNDS {
            self.touch_those_behind(&mut call);
            let left_over = !self.due.is_empty() || self.next_at_ceiling(call.now).is_some();
            if call.touched.is_empty() && !left_over {
                break;
            }
            self.serve_touched(&mut call);
            if call.touched.is_empty() {
                break;
            }
        }
        for pool in std::mem::take(&mut call.touched) {
            push_new(&mut self.due, &pool);
            push_new(&mut call.told, &pool);
            call.more = true;
        }
        self.pokes.append(&mut call.pokes);
        let running = self.counts.total(GLOBAL_FIELD);
        if self.claims_wait(call.now) && (running < call.running || call.held_back) {
            self.wake_claims = Some(self.aside[0].0.clone());
        }
        let line = call.gateway.as_ref().map(|g| &self.lines[g]);
        OrderReply {
            line: line.map_or(0, |l| l.line),
            mute_ms: line.map_or(0, |l| l.mute_ms(call.now)),
            more: call.more,
            now: call.now,
            turn: self.turns,
            global: self.counts.total(GLOBAL_FIELD),
            pools: call.told.iter().map(|p| self.counts_of(p)).collect(),
            grants: call.grants,
            seeded: call.seeded,
            aside: self
                .aside
                .iter()
                .map(|(name, until)| (name.clone(), until - call.now))
                .collect(),
            tally: call.tally,
            script_us: 0,
        }
    }

    fn counts_of(&self, pool: &str) -> OrderCounts {
        let order = self.pools.get(pool).map(|p| &p.order);
        let price = self.prices.get(pool);
        OrderCounts {
            pool: pool.to_string(),
            slots: self.counts.total(&pool_field(pool)),
            waiting: order.map_or(0, |o| o.waiting()),
            waiting_keys: order.map_or(0, |o| o.waiting_keys()),
            hold_ms: price.map_or(0.0, |p| p.hold_ms),
            holds: price.map_or(0.0, |p| p.holds),
        }
    }

    fn collect(&mut self, gateway: &str, call: &mut Call) {
        let offers = self.offers.remove(gateway).unwrap_or_default();
        if offers.is_empty() {
            return;
        }
        let mut offers: Vec<Offer> = offers.into_values().collect();
        offers.sort_by_key(|o| o.turn);
        call.tally.taken += offers.len() as u64;
        for offer in offers {
            let id = offer_id(gateway, offer.grant.id);
            self.holds.remove(&id);
            self.counts.take_over(&hold_owner(&id), gateway);
            call.grants.push(offer.grant);
        }
        let line = self.lines.get_mut(gateway).expect("it has called");
        line.strikes = 0;
    }

    // ---- what a gateway has to say -------------------------------------------

    fn take_in(
        &mut self,
        by: &OrderCaller,
        pool: &str,
        config: &OrderConfig,
        waiters: &[OrderWaiter],
        call: &mut Call,
    ) {
        call.touch(pool);
        if self.is_aside(pool) {
            return;
        }
        self.pool_mut(pool, by.algorithm, call.now).config = config.clone();
        for w in waiters {
            self.join(&by.gateway, w, pool, call);
        }
    }

    fn take_back_slot(&mut self, by: &OrderCaller, r: &OrderRelease, call: &mut Call) {
        call.touch(&r.pool);
        self.settle(r, call.now);
        if !self.pass_on(&by.gateway, r, call) {
            for (field, n) in taken(&r.pool, &r.tenant, &r.key, r.slots) {
                self.counts.free(&by.gateway, &field, n);
            }
            self.recount(&r.pool, &[r.tenant], &[r.key]);
        }
    }

    fn let_go(&mut self, by: &OrderCaller, ids: &[u64], call: &mut Call) {
        let line = self.lines[&by.gateway].line;
        for id in ids {
            if self.offered(&by.gateway, *id) {
                call.tally.refunded += 1;
                self.take_back(&by.gateway, *id, call);
            } else {
                self.drop_place(&by.gateway, line, *id, Some(call));
            }
        }
    }

    // ---- joining the line ---------------------------------------------------

    fn pool_mut(&mut self, pool: &str, algorithm: FairshareAlgorithm, now: u64) -> &mut PoolState {
        if !self.pools.contains_key(pool) {
            // By the clock, so that not even a backend that lost everything
            // names two ledgers alike.
            self.last_ledger = (now * 1_000).max(self.last_ledger + 1);
            let state = PoolState {
                order: PoolOrder::new(self.last_ledger, algorithm, 1),
                config: OrderConfig::default(),
                arrivals: 0,
                seeded: false,
                tickets: HashMap::new(),
            };
            self.pools.insert(pool.to_string(), state);
        }
        self.pools.get_mut(pool).expect("just made")
    }

    fn join(&mut self, gateway: &str, w: &OrderWaiter, pool: &str, call: &mut Call) {
        let line = self.lines[gateway].line;
        let here = |waits: &HashMap<(String, u64), BTreeMap<u64, Waiting>>, line: u64| {
            let waits = waits.get(&(gateway.to_string(), line));
            waits.is_some_and(|w1| w1.contains_key(&w.id))
        };
        if self.offered(gateway, w.id) || here(&self.waits, line) {
            return;
        }
        let ticket = Ticket {
            gateway: gateway.to_string(),
            line,
            id: w.id,
        };
        if w.line != 0 && here(&self.waits, w.line) {
            self.move_ticket(w.line, ticket);
            return;
        }

        let running = [
            self.counts.total(&tenant_field(pool, &w.tenant)),
            self.counts.total(&key_field(pool, &w.key)),
        ];
        let p = self.pools.get_mut(pool).expect("made for the call");
        let member = Member {
            group: &w.group,
            group_weight: w.group_weight,
            tenant: w.tenant,
            tenant_weight: w.tenant_weight,
            tenant_cap: w.tenant_cap,
            key: w.key,
            key_weight: w.key_weight,
            key_cap: w.key_cap,
            end_user: None,
        };
        p.order.meta_running(&member, running);
        let grant = |charged: Charged| OrderGrant {
            id: w.id,
            pool: pool.to_string(),
            tenant: w.tenant,
            key: w.key,
            slots: w.slots,
            charged,
        };

        // The slot held for its session never stopped counting.
        let held = w.hold.as_ref().filter(|id| {
            let owner = hold_owner(id);
            let holds = |field: String| self.counts.held(&owner, &field) > 0;
            self.holds.contains_key(*id)
                && w.slots == 1
                && holds(tenant_field(pool, &w.tenant))
                && holds(key_field(pool, &w.key))
        });
        if let Some(id) = held.cloned() {
            let charged = p.order.serve_held(w.tenant, w.key, None, w.cost);
            self.holds.remove(&id);
            self.hand_out(gateway, grant(charged), Some(&hold_owner(&id)), call);
            return;
        }
        let at_cap = |running: usize, cap: usize| cap > 0 && running >= cap;
        let nobody_waits = p.order.waiting() == 0;
        if nobody_waits
            && self.counts.total(GLOBAL_FIELD) < self.ceiling_of(pool, call.now)
            && !at_cap(running[0], w.tenant_cap)
            && !at_cap(running[1], w.key_cap)
            && self.room(pool, call.now).fits(w.slots)
        {
            self.pass_claims(pool, call.now);
            let p = self.pools.get_mut(pool).expect("made for the call");
            let charged = p.order.serve_now(w.tenant, w.key, w.cost);
            self.hand_out(gateway, grant(charged), None, call);
            return;
        }

        let p = self.pools.get_mut(pool).expect("made for the call");
        p.arrivals += 1;
        let place = Place {
            arrival: call.now.saturating_sub(w.age_ms),
            id: p.arrivals,
        };
        p.order.enqueue(w.key, place);
        p.tickets.insert(place.id, ticket.clone());
        if let Some(id) = &w.hold {
            self.hold_tickets.insert(id.clone(), ticket);
        }
        let waiting = Waiting {
            pool: pool.to_string(),
            key: w.key,
            place,
            cost: w.cost,
            slots: w.slots,
            hold: w.hold.clone(),
        };
        let line = (gateway.to_string(), line);
        self.waits.entry(line).or_default().insert(w.id, waiting);
    }

    /// A request waits in an old line of its gateway still: it keeps its
    /// place under the new one.
    fn move_ticket(&mut self, from: u64, ticket: Ticket) {
        let waiting = self.take_waiting(&ticket.gateway, from, ticket.id);
        let waiting = waiting.expect("the caller has looked");
        let p = self.pools.get_mut(&waiting.pool).expect("someone waits");
        p.tickets.insert(waiting.place.id, ticket.clone());
        if let Some(id) = &waiting.hold {
            self.hold_tickets.insert(id.clone(), ticket.clone());
        }
        let line = (ticket.gateway, ticket.line);
        let waits = self.waits.entry(line).or_default();
        waits.insert(ticket.id, waiting);
    }

    fn take_waiting(&mut self, gateway: &str, line: u64, id: u64) -> Option<Waiting> {
        let line = (gateway.to_string(), line);
        let waits = self.waits.get_mut(&line)?;
        let waiting = waits.remove(&id);
        if waits.is_empty() {
            self.waits.remove(&line);
        }
        waiting
    }

    /// The request at `ticket` is served or gone: forget that a session's
    /// held slot is for it.
    fn forget_hold_ticket(&mut self, hold: Option<&String>, ticket: &Ticket) {
        if let Some(id) = hold {
            if self.hold_tickets.get(id) == Some(ticket) {
                self.hold_tickets.remove(id);
            }
        }
    }

    /// Take a request out of its line, if it is there. `call`: somebody else
    /// may go now.
    fn drop_place(&mut self, gateway: &str, line: u64, id: u64, call: Option<&mut Call>) {
        let Some(w) = self.take_waiting(gateway, line, id) else {
            return;
        };
        let ticket = Ticket {
            gateway: gateway.to_string(),
            line,
            id,
        };
        self.forget_hold_ticket(w.hold.as_ref(), &ticket);
        let p = self.pools.get_mut(&w.pool).expect("someone waits");
        p.tickets.remove(&w.place.id);
        p.order.leave(w.key, w.place);
        if let Some(call) = call {
            call.touch(&w.pool);
        }
    }

    // ---- slots --------------------------------------------------------------

    /// Give a slot that has been billed. `counted`: whose it was, for one
    /// that never stopped counting.
    fn hand_out(&mut self, to: &str, grant: OrderGrant, counted: Option<&str>, call: &mut Call) {
        let direct = call.is_by(to);
        let offer = offer_id(to, grant.id);
        let owner = if direct {
            to.to_string()
        } else {
            hold_owner(&offer)
        };
        if counted != Some(owner.as_str()) {
            for (field, n) in taken(&grant.pool, &grant.tenant, &grant.key, grant.slots) {
                if let Some(from) = counted {
                    self.counts.free(from, &field, n);
                }
                self.counts.add(&owner, &field, n as isize);
            }
            if let Some(from) = counted {
                // The count of held slots, where it was one.
                self.counts.free(from, &held_field(&grant.pool), 1);
            }
        }
        #[cfg(test)]
        self.has_served(&grant, counted.is_none());
        if direct {
            call.grants.push(grant);
            return;
        }
        let turn = self.next_turn(call.now);
        self.holds.insert(offer, call.now + OFFER_MS);
        call.pokes.insert(to.to_string(), turn);
        let offers = self.offers.entry(to.to_string()).or_default();
        offers.insert(grant.id, Offer { turn, grant });
    }

    fn settle(&mut self, r: &OrderRelease, now: u64) {
        let at = &r.charged;
        let (held_ms, cost) = match r.end {
            OrderEnd::Undo => {
                if let Some(p) = self.pools.get_mut(&r.pool) {
                    p.order.settle(at, -at.cost);
                }
                return;
            }
            OrderEnd::Pardon { held_ms } => (held_ms, None),
            OrderEnd::Settle { held_ms, cost } => (held_ms, Some(cost)),
        };
        let price = self.prices.entry(r.pool.clone()).or_default();
        price.at = now;
        price.hold_ms = price.hold_ms * RATE_DECAY + held_ms;
        price.holds = price.holds * RATE_DECAY + 1.0;
        let ms = held_ms * r.slots as f64;
        let Some(cost) = cost.filter(|cost| *cost > 0.0 && ms > 0.0) else {
            return;
        };
        price.cost = price.cost * RATE_DECAY + cost;
        price.slot_ms = price.slot_ms * RATE_DECAY + ms;
        let bill = ms * price.cost / price.slot_ms;
        let Some(p) = self.pools.get_mut(&r.pool) else {
            return;
        };
        if !p.order.settle(at, bill - at.cost) {
            p.order.bill(r.tenant, r.key, bill);
        }
    }

    /// Requests of these tenants and keys ended: let the pool's order know
    /// how many run now.
    fn recount(&mut self, pool: &str, tenants: &[Uuid], keys: &[Uuid]) {
        let Some(p) = self.pools.get_mut(pool) else {
            return;
        };
        let count = |id: &Uuid, field: String| (*id, self.counts.total(&field));
        let tenants = tenants.iter().map(|t| count(t, tenant_field(pool, t)));
        let keys = keys.iter().map(|k| count(k, key_field(pool, k)));
        p.order
            .recount(&tenants.collect::<Vec<_>>(), &keys.collect::<Vec<_>>());
    }

    /// Keep the slot of a session's finished step for the next one: give it
    /// to that one if it waits already, else hold it.
    fn pass_on(&mut self, gateway: &str, r: &OrderRelease, call: &mut Call) -> bool {
        let Some(hold) = r.hold.as_ref().filter(|_| r.slots == 1) else {
            return false;
        };
        let now = call.now;
        let since = now.saturating_sub(hold.remember.as_millis().max(1) as u64);
        let mut old: Vec<(u64, String)> = self
            .recent
            .iter()
            .filter(|(_, at)| **at <= since)
            .map(|(id, at)| (*at, id.clone()))
            .collect();
        old.sort();
        for (_, id) in old.into_iter().take(FORGET_FINISHED_PER_CALL) {
            self.recent.remove(&id);
            self.chain.remove(&id);
        }
        let before = self.recent.insert(hold.id.clone(), now);
        let before = before.filter(|at| *at > since);
        let ttl = hold.ttl.as_millis().max(1) as u64;
        let arrived = now.saturating_sub(hold.arrived_ago.as_millis() as u64);
        let chained = before.is_some_and(|at| arrived <= at + ttl);
        let run = match before {
            Some(_) => self.chain.get(&hold.id).copied().unwrap_or(0),
            None => 0,
        };
        let waited = self
            .pools
            .get(&r.pool)
            .is_some_and(|p| p.order.waiting() > 0)
            || self.at_ceiling.iter().any(|pools| !pools.is_empty())
            || self.claims_wait(now);
        let starving = self.starving.get(&r.pool).is_some_and(|until| *until > now);
        if !starving {
            self.starving.remove(&r.pool);
        }
        let held = held_field(&r.pool);
        let slot = taken(&r.pool, &r.tenant, &r.key, 1);
        let can = chained
            && !starving
            && (!waited || run < hold.max_run.max(1))
            && self.counts.total(&held) < hold.max_held
            && !self.holds.contains_key(&hold.id)
            && slot.iter().all(|(f, _)| self.counts.held(gateway, f) > 0);
        if !can {
            self.chain.remove(&hold.id);
            return false;
        }
        if waited {
            self.chain.insert(hold.id.clone(), run + 1);
        } else {
            self.chain.remove(&hold.id);
        }
        if self.pass_to_next(gateway, r, &hold.id, call) {
            #[cfg(test)]
            {
                self.passed_on += 1;
            }
            return true;
        }
        let owner = hold_owner(&hold.id);
        for (field, _) in &slot {
            self.counts.free(gateway, field, 1);
            self.counts.add(&owner, field, 1);
        }
        self.counts.add(&owner, &held, 1);
        self.holds.insert(hold.id.clone(), now + ttl);
        true
    }

    /// The session's next step waits already: it goes on in the slot of the
    /// one that ended.
    fn pass_to_next(&mut self, gateway: &str, r: &OrderRelease, id: &str, call: &mut Call) -> bool {
        let Some(next) = self.hold_tickets.get(id).cloned() else {
            return false;
        };
        if !self.stands(&next) {
            return false;
        }
        let line = (next.gateway.clone(), next.line);
        let Some(w) = self.waits.get(&line).and_then(|w| w.get(&next.id)) else {
            return false;
        };
        if w.pool != r.pool || w.key != r.key || w.slots != 1 {
            return false;
        }
        if !call.is_by(&next.gateway) && !self.reachable(&next.gateway, call.now) {
            return false;
        }
        if self.pools[&r.pool].order.keys[&w.key].tenant != r.tenant {
            return false;
        }
        let w = self
            .take_waiting(&next.gateway, next.line, next.id)
            .expect("just seen");
        self.forget_hold_ticket(w.hold.as_ref(), &next);
        let p = self.pools.get_mut(&r.pool).expect("someone waits");
        p.tickets.remove(&w.place.id);
        let charged = p.order.serve_held(r.tenant, r.key, Some(w.place), w.cost);
        let grant = OrderGrant {
            id: next.id,
            pool: w.pool,
            tenant: r.tenant,
            key: r.key,
            slots: 1,
            charged,
        };
        self.hand_out(&next.gateway, grant, Some(gateway), call);
        true
    }

    /// Slots held for sessions in `pool`, the first to run out first.
    fn held_in(&self, pool: &str) -> Vec<String> {
        let field = held_field(pool);
        let mut held: Vec<(u64, &String)> = self
            .holds
            .iter()
            .filter(|(id, _)| self.counts.held(&hold_owner(id), &field) > 0)
            .map(|(id, until)| (*until, id))
            .collect();
        held.sort();
        held.into_iter().map(|(_, id)| id.clone()).collect()
    }

    /// Free a slot held for a session.
    fn free_hold(&mut self, id: &str, call: &mut Call) {
        self.holds.remove(id);
        let freed = self.counts.reclaim(&hold_owner(id));
        let pool = freed.iter().find_map(|(f, _)| f.strip_prefix("p|"));
        let Some(pool) = pool else {
            return;
        };
        let named = |kind: &str| {
            let of = format!("{kind}|{pool}|");
            let ids = freed.iter().filter_map(|(f, _)| f.strip_prefix(&of));
            ids.filter_map(|id| Uuid::parse_str(id).ok())
                .collect::<Vec<_>>()
        };
        self.recount(pool, &named("t"), &named("k"));
        call.touch(pool);
    }

    // ---- lines and offers ---------------------------------------------------

    /// A number for a new line or offer, higher than all before. By the clock,
    /// so that a backend that lost everything does not name a line like one
    /// some gateway still believes its requests to stand in.
    fn next_turn(&mut self, now: u64) -> u64 {
        self.turns = (now * 1_000).max(self.turns + 1);
        self.turns
    }

    fn stands(&self, t: &Ticket) -> bool {
        self.lines.get(&t.gateway).is_some_and(|l| l.line == t.line)
    }

    fn offered(&self, gateway: &str, id: u64) -> bool {
        self.offers
            .get(gateway)
            .is_some_and(|o| o.contains_key(&id))
    }

    /// Whether an offer to `gateway` has a chance to be collected.
    fn reachable(&self, gateway: &str, now: u64) -> bool {
        self.is_live(gateway, now)
            && (self.listening.contains(gateway) || self.lines[gateway].seen + SEEN_MS >= now)
    }

    /// Nothing `gateway` has in line or on offer counts any more. `lapsed`:
    /// it left an offer lying, so it is asked to wait before it lines up
    /// again, longer each time.
    fn void(&mut self, gateway: &str, lapsed: bool, call: &mut Call) {
        let turn = self.next_turn(call.now);
        let new = Line {
            epoch: 0,
            line: turn,
            seen: 0,
            strikes: 0,
            struck: 0,
            until: 0,
        };
        match self.lines.get_mut(gateway) {
            Some(line) => {
                if lapsed || !call.is_by(gateway) {
                    call.tally.voided += 1;
                }
                self.voided.push_back((gateway.to_string(), line.line));
                line.line = turn;
                if lapsed {
                    let again = line.strikes > 0 && call.now <= line.struck + STRIKE_MS;
                    line.strikes = if again { line.strikes + 1 } else { 1 };
                    line.struck = call.now;
                    let mute = match line.strikes {
                        1 => 0,
                        n => (125 << n.min(6)).min(MAX_MUTE_MS),
                    };
                    line.until = call.now + mute;
                }
            }
            None => {
                self.lines.insert(gateway.to_string(), new);
            }
        }
        let offers = self.offers.get(gateway).into_iter().flatten();
        let mut offers: Vec<(u64, u64)> = offers.map(|(id, o)| (o.turn, *id)).collect();
        offers.sort();
        *match lapsed {
            true => &mut call.tally.lapsed,
            false => &mut call.tally.refunded,
        } += offers.len() as u64;
        for (_, id) in offers {
            self.take_back(gateway, id, call);
        }
    }

    /// An offer is not collected: its bill is undone and its slot free.
    fn take_back(&mut self, gateway: &str, id: u64, call: &mut Call) {
        let offers = self.offers.get_mut(gateway).expect("the caller has looked");
        let grant = offers.remove(&id).expect("the caller has looked").grant;
        if offers.is_empty() {
            self.offers.remove(gateway);
        }
        let hold = offer_id(gateway, id);
        self.holds.remove(&hold);
        self.counts.reclaim(&hold_owner(&hold));
        if let Some(p) = self.pools.get_mut(&grant.pool) {
            p.order.settle(&grant.charged, -grant.charged.cost);
        }
        self.recount(&grant.pool, &[grant.tenant], &[grant.key]);
        call.touch(&grant.pool);
    }

    /// Held slots that ran out are freed, and offers taken back with
    /// everything else of the gateway that left them.
    fn expire(&mut self, call: &mut Call) {
        self.count_again(call);
        let due = self.holds.iter().filter(|(_, until)| **until <= call.now);
        let mut due: Vec<(u64, String)> = due.map(|(id, until)| (*until, id.clone())).collect();
        due.sort();
        if due.len() > EXPIRED_PER_CALL {
            due.truncate(EXPIRED_PER_CALL);
            call.more = true;
        }
        for (_, id) in due {
            if !self.holds.contains_key(&id) {
                continue;
            }
            let offer = id.strip_prefix("offer:").and_then(|o| o.rsplit_once('|'));
            let offer =
                offer.filter(|(gateway, id)| id.parse().is_ok_and(|id| self.offered(gateway, id)));
            match offer {
                Some((gateway, _)) => {
                    #[cfg(test)]
                    {
                        self.lapses += 1;
                    }
                    self.void(gateway, true, call);
                }
                None => self.free_hold(&id, call),
            }
        }
    }

    fn sweep(&mut self, call: &mut Call) {
        let mut left = SWEEP_PER_CALL;
        while let Some(line) = self.voided.front().cloned() {
            let waits = self.waits.get(&line);
            let ids: Vec<u64> = waits
                .into_iter()
                .flat_map(|w| w.keys().take(left).copied())
                .collect();
            for id in &ids {
                self.drop_place(&line.0, line.1, *id, Some(call));
            }
            left -= ids.len();
            if self.waits.contains_key(&line) {
                return;
            }
            self.voided.pop_front();
        }
    }

    // ---- serving ------------------------------------------------------------

    fn waits(&self, pool: &str) -> bool {
        self.pools.get(pool).is_some_and(|p| p.order.waiting() > 0)
    }

    /// What `pool` may fill now (the rules of `Pool::effective_with`,
    /// with real queues in place of marks).
    fn room(&mut self, pool: &str, now: u64) -> Room {
        let used = self.counts.total(&pool_field(pool));
        let config = self.pools[pool].config.clone();
        let Some(other) = sibling(pool) else {
            return Room {
                slots: config.cap,
                alone: true,
                used,
            };
        };
        let interactive = self.counts.total(&pool_field(&other));
        if !is_background(pool) {
            let mut reserved = self.counts.total(&requests_field(&other));
            // One more for background work that is below its floor.
            if used + reserved < config.cap && self.next_fits_floor(&other) {
                reserved += 1;
            }
            return Room {
                slots: config.cap.saturating_sub(reserved),
                alone: true,
                used,
            };
        }
        let requests = self.counts.total(&requests_field(pool));
        let floor = if requests + interactive < config.model_cap {
            config.floor
        } else {
            0
        };
        if self.waits(&other) || !self.at_ceiling[0].is_empty() || self.claims_wait(now) {
            return Room {
                slots: used.max(floor),
                alone: false,
                used,
            };
        }
        let share = config.global_share;
        let global = share.saturating_sub(self.counts.total(GLOBAL_FIELD));
        let slots = config.cap.saturating_sub(interactive);
        Room {
            slots: slots.min(used + global).max(floor),
            alone: true,
            used,
        }
    }

    /// Whether the background pool `pool` would go on to fill its floor with
    /// the request it serves next.
    fn next_fits_floor(&mut self, pool: &str) -> bool {
        let used = self.counts.total(&pool_field(pool));
        let Some(p) = self.pools.get_mut(pool) else {
            return false;
        };
        let floor = p.config.floor;
        if used >= floor {
            return false;
        }
        let Some((_, key)) = p.order.peek(floor) else {
            return false;
        };
        let place = p.order.head(&key).expect("it waits");
        let t = &p.tickets[&place.id];
        let waits = &self.waits[&(t.gateway.clone(), t.line)];
        used + waits[&t.id].slots <= floor
    }

    fn wait_for_ceiling(&mut self, pool: &str) {
        push_new(&mut self.at_ceiling[usize::from(is_background(pool))], pool);
    }

    fn leave_ceiling(&mut self, pool: &str) {
        for pools in &mut self.at_ceiling {
            pools.retain(|p| p != pool);
        }
    }

    /// Whether other models' work is what keeps the background pool `pool`
    /// from its next slot. Nothing that ends there touches the pool, so it is
    /// noted when to look again.
    fn note_if_behind(&mut self, pool: &str, now: u64) {
        let Some(other) = sibling(pool).filter(|_| is_background(pool)) else {
            return;
        };
        if self.waits(&other) {
            return;
        }
        let config = &self.pools[pool].config;
        let (share, cap) = (config.global_share, config.cap);
        let running = self.counts.total(GLOBAL_FIELD);
        let below = if self.at_ceiling[0].is_empty() && !self.claims_wait(now) {
            let used = self.counts.total(&pool_field(pool));
            let room = cap.saturating_sub(self.counts.total(&pool_field(&other)));
            if used + share.saturating_sub(running) >= room {
                return;
            }
            share.min(running)
        } else {
            share
        };
        self.behind_others.push((pool.to_string(), below));
    }

    fn touch_those_behind(&mut self, call: &mut Call) {
        if !self.at_ceiling[0].is_empty() || self.claims_wait(call.now) {
            return;
        }
        let running = self.counts.total(GLOBAL_FIELD);
        for (pool, below) in &self.behind_others {
            if running < *below {
                call.touch(pool);
            }
        }
    }

    /// Serve the pools something was freed in, and those left over.
    fn serve_touched(&mut self, call: &mut Call) {
        let mut todo: Vec<String> = Vec::new();
        let mut pools = std::mem::take(&mut call.touched);
        for pool in std::mem::take(&mut self.due) {
            push_new(&mut pools, &pool);
        }
        for pool in pools {
            let other = sibling(&pool);
            // Interactive work first.
            let pair = if is_background(&pool) {
                [other, Some(pool.clone())]
            } else {
                [Some(pool.clone()), other]
            };
            for p in pair.into_iter().flatten() {
                if self.pools.contains_key(&p) {
                    push_new(&mut todo, &p);
                } else if p == pool {
                    push_new(&mut call.told, &p);
                }
            }
        }
        for pool in &todo {
            push_new(&mut call.told, pool);
        }
        if self.at_ceiling.iter().all(Vec::is_empty) {
            for pool in &todo {
                self.serve(pool, usize::MAX, call);
            }
        } else {
            self.take_turns(&todo, call);
        }
        for pool in &todo {
            self.drop_if_idle(pool);
        }
    }

    /// The global ceiling was full: pools take turns, a slot each.
    fn take_turns(&mut self, todo: &[String], call: &mut Call) {
        for pool in todo {
            if self.waits(pool) {
                self.wait_for_ceiling(pool);
            }
        }
        for _ in 0..CEILING_TURNS {
            if call.grants_left == 0 {
                break;
            }
            let Some(pool) = self.next_at_ceiling(call.now) else {
                return;
            };
            self.leave_ceiling(&pool);
            if self.serve(&pool, 1, call) > 0 && self.waits(&pool) {
                self.wait_for_ceiling(&pool);
            }
        }
        call.more |= self.next_at_ceiling(call.now).is_some();
    }

    /// The pool whose turn it is below its ceiling.
    fn next_at_ceiling(&self, now: u64) -> Option<String> {
        let running = self.counts.total(GLOBAL_FIELD);
        let below = |pool: &&String| {
            !self.pools.contains_key(*pool) || running < self.ceiling_of(pool, now)
        };
        self.at_ceiling.iter().flatten().find(below).cloned()
    }

    /// Serve who is next in `pool` while there is room, at most `most` of
    /// them. How many got a slot.
    fn serve(&mut self, pool: &str, most: usize, call: &mut Call) -> usize {
        let mut served = 0;
        self.behind_others.retain(|(p, _)| p != pool);
        while self.waits(pool) {
            if served == most {
                return served;
            }
            if call.grants_left == 0 {
                push_new(&mut self.due, pool);
                call.more = true;
                return served;
            }
            let running = self.counts.total(GLOBAL_FIELD);
            let ceiling = self.ceiling_of(pool, call.now);
            if running >= ceiling {
                call.held_back |= running < self.pools[pool].config.global_cap;
                self.wait_for_ceiling(pool);
                return served;
            }
            let room = self.room(pool, call.now);
            if !room.fits(1) {
                self.note_if_behind(pool, call.now);
                return served;
            }
            let p = self.pools.get_mut(pool).expect("someone waits");
            let slots = room.slots.min(room.used + ceiling - running);
            let Some((tenant, key)) = p.order.pick(slots) else {
                return served;
            };
            let place = p.order.head(&key).expect("it was picked");
            let ticket = p.tickets[&place.id].clone();
            if !self.stands(&ticket) {
                if call.drops_left == 0 {
                    push_new(&mut self.due, pool);
                    call.more = true;
                    return served;
                }
                call.drops_left -= 1;
                self.drop_place(&ticket.gateway, ticket.line, ticket.id, None);
                // Interactive work left a slot free for this one.
                if let Some(other) = sibling(pool).filter(|o| is_background(pool) && self.waits(o))
                {
                    call.touch(&other);
                }
                continue;
            }
            if !call.is_by(&ticket.gateway) && !self.reachable(&ticket.gateway, call.now) {
                call.grants_left -= 1;
                self.void(&ticket.gateway, false, call);
                continue;
            }
            let line = (ticket.gateway.clone(), ticket.line);
            // It waits for all its slots rather than let smaller ones past.
            if !room.fits(self.waits[&line][&ticket.id].slots) {
                self.note_if_behind(pool, call.now);
                return served;
            }
            self.pass_claims(pool, call.now);
            let w = self
                .take_waiting(&ticket.gateway, ticket.line, ticket.id)
                .expect("just seen");
            self.forget_hold_ticket(w.hold.as_ref(), &ticket);
            let p = self.pools.get_mut(pool).expect("someone waits");
            p.tickets.remove(&place.id);
            let charged = p.order.serve(key, place, w.cost, false);
            let grant = OrderGrant {
                id: ticket.id,
                pool: w.pool,
                tenant,
                key,
                slots: w.slots,
                charged,
            };
            self.hand_out(&ticket.gateway, grant, None, call);
            call.grants_left -= 1;
            served += 1;
        }
        self.leave_ceiling(pool);
        served
    }

    // ---- gateways that claim ------------------------------------------------

    /// A gateway that has not begun with the order yet, or has left it for a
    /// moment, claims and frees slots without it. The counts are the same for
    /// both, but the order also keeps how many run under each tenant and key
    /// it knows: every such change is noted while there is an order.
    pub(crate) fn changed_outside(&mut self, field: &str) {
        if self.pools.is_empty() || self.outside_too_many {
            return;
        }
        let who = field.strip_prefix("t|").or(field.strip_prefix("k|"));
        let pool = who.and_then(|who| who.rsplit_once('|')).map(|(p, _)| p);
        // An order that is yet to be made reads the counts then.
        if pool.is_some_and(|pool| self.pools.contains_key(pool)) {
            self.outside.insert(field.to_string());
            if self.outside.len() > OUTSIDE_MOST {
                self.outside.clear();
                self.outside_too_many = true;
                self.mixed = true;
            }
        }
    }

    /// The held slots that ran out, for a gateway that claims to free. An offer
    /// is the order's to take back, if there is one.
    pub(crate) fn expired_holds(&self, now: u64) -> Vec<String> {
        let due = self.holds.iter().filter(|(id, until)| {
            let there_is_one = !self.pools.is_empty() || !self.lines.is_empty();
            **until <= now && !(there_is_one && id.starts_with("offer:"))
        });
        due.map(|(id, _)| id.clone()).collect()
    }

    /// What it does here when a gateway claims a slot without the order, where
    /// nothing is in its way: `SLOT_ACQUIRE`. For tests of the two together.
    #[doc(hidden)]
    pub fn claim(
        &mut self,
        gateway: &str,
        now: u64,
        pool: &str,
        [tenant, key]: [Uuid; 2],
        slots: usize,
    ) -> bool {
        self.claim_below(gateway, now, pool, [tenant, key], slots, usize::MAX)
    }

    /// [`ClusterOrder::claim`] with the global ceiling in its way, which it
    /// then waits for.
    #[doc(hidden)]
    pub fn claim_below(
        &mut self,
        gateway: &str,
        now: u64,
        pool: &str,
        [tenant, key]: [Uuid; 2],
        slots: usize,
        ceiling: usize,
    ) -> bool {
        if !self.is_live(gateway, now) {
            return false;
        }
        for id in self.expired_holds(now) {
            self.holds.remove(&id);
            for (field, _) in self.counts.reclaim(&hold_owner(&id)) {
                self.changed_outside(&field);
            }
        }
        if is_background(pool) && self.claims_wait > now {
            return false;
        }
        if self.counts.total(GLOBAL_FIELD) >= ceiling {
            if !is_background(pool) {
                self.claims_wait = now + CLAIM_WAITS_MS;
            }
            return false;
        }
        for (field, n) in taken(pool, &tenant, &key, slots) {
            self.counts.add(gateway, &field, n as isize);
            self.changed_outside(&field);
        }
        if !is_background(pool) {
            self.claims_passed = 0;
        }
        true
    }

    /// As [`ClusterOrder::claim`], when it gives the slot back:
    /// `SLOT_RELEASE`.
    #[doc(hidden)]
    pub fn unclaim(&mut self, gateway: &str, pool: &str, [tenant, key]: [Uuid; 2], slots: usize) {
        for (field, n) in taken(pool, &tenant, &key, slots) {
            if self.counts.held(gateway, &field) > 0 {
                self.counts.free(gateway, &field, n);
                self.changed_outside(&field);
            }
        }
    }

    /// Let the order know of what was noted. Otherwise a tenant could pass
    /// its cap, or wait below it for good.
    fn count_again(&mut self, call: &mut Call) {
        let mut changed = BTreeMap::new();
        while changed.len() < OUTSIDE_PER_CALL {
            let Some(field) = self.outside.pop_first() else {
                break;
            };
            changed.insert(field, 1);
        }
        call.more |= !self.outside.is_empty();
        self.recount_changed(changed, call);
    }

    // ---- gateways that go ---------------------------------------------------

    /// Everything `gateway` is recorded as holding becomes `new`.
    fn replace_holdings(&mut self, gateway: &str, new: Vec<(String, usize)>, call: &mut Call) {
        let mut changed: BTreeMap<String, isize> = BTreeMap::new();
        for (field, n) in self.counts.reclaim(gateway) {
            *changed.entry(field).or_default() -= n as isize;
        }
        for (field, n) in new {
            self.counts.add(gateway, &field, n as isize);
            *changed.entry(field).or_default() += n as isize;
        }
        self.recount_changed(changed, call);
    }

    /// These counts changed by so much, other than by a request that ended.
    fn recount_changed(&mut self, changed: BTreeMap<String, isize>, call: &mut Call) {
        // By pool, as text, so that they are served in one order.
        let mut pools: BTreeMap<String, [Vec<Uuid>; 2]> = BTreeMap::new();
        for (field, n) in changed {
            if n == 0 {
                continue;
            }
            if let Some(pool) = field.strip_prefix("p|") {
                pools.entry(pool.to_string()).or_default();
            }
            for (i, kind) in ["t|", "k|"].iter().enumerate() {
                let who = field.strip_prefix(kind).and_then(|f| f.rsplit_once('|'));
                if let Some((pool, id)) = who {
                    let id = Uuid::parse_str(id).expect("holdings name tenants and keys");
                    pools.entry(pool.to_string()).or_default()[i].push(id);
                }
            }
        }
        for (pool, [tenants, keys]) in pools {
            self.recount(&pool, &tenants, &keys);
            call.touch(&pool);
        }
    }

    /// Expired gateways, the longest dead first.
    fn expired(&self, now: u64) -> Vec<String> {
        let gone = self.replicas.iter().filter(|(_, until)| **until <= now);
        let mut gone: Vec<(u64, &String)> = gone.map(|(g, until)| (*until, g)).collect();
        gone.sort();
        gone.into_iter().map(|(_, g)| g.clone()).collect()
    }

    fn beat(&mut self, algorithm: FairshareAlgorithm, now: u64) -> OrderLive {
        // Whoever takes a gateway off takes its line along, unless it takes
        // no part: then gateways that do not have been here unseen.
        let known = |gateway: &String| self.replicas.contains_key(gateway);
        self.mixed |= !self.lines.keys().all(known);
        let ordered = self.all_take_part(algorithm, now);
        let mut tally = OrderTally::default();
        if !ordered {
            self.old_beat(now);
        } else {
            let mut call = Call::new(None, now, self.counts.total(GLOBAL_FIELD));
            self.expire(&mut call);
            for gone in self.expired(now) {
                if self.lines.contains_key(&gone) {
                    self.void(&gone, false, &mut call);
                    self.lines.remove(&gone);
                }
                self.replace_holdings(&gone, Vec::new(), &mut call);
                self.forget_gateway(&gone);
            }
            self.aside.retain(|(_, until)| *until > now);
            self.look_after_pools(&mut call);
            tally = self.end(call).tally;
            let pools = &self.pools;
            self.prices
                .retain(|pool, p| pools.contains_key(pool) || p.at + PRICE_TTL_MS > now);
        }
        let live = self.live(now);
        OrderLive {
            live,
            ordered,
            tally,
            script_us: 0,
        }
    }

    /// The housekeeping of the pools whose turn it is, and a look whether
    /// somebody waits there for nothing.
    fn look_after_pools(&mut self, call: &mut Call) {
        let (before, after): (Vec<&String>, Vec<&String>) =
            self.pools.keys().partition(|pool| **pool <= self.beat_at);
        let turns = after.into_iter().chain(before).take(POOLS_PER_BEAT);
        let turns: Vec<String> = turns.cloned().collect();
        let mut quiet = 0;
        for pool in turns {
            let p = self.pools.get_mut(&pool).expect("it was listed");
            quiet += p.order.quiet.len();
            // The first always fits (`MAX_QUIET_TENANTS`).
            if quiet > QUIET_PER_BEAT {
                break;
            }
            p.order.forget_quiet_tenants();
            call.touch(&pool);
            self.beat_at = pool;
        }
    }

    fn forget_gateway(&mut self, gateway: &str) {
        self.replicas.remove(gateway);
        self.ordering.remove(gateway);
    }

    fn old_beat(&mut self, now: u64) {
        for gone in self.expired(now) {
            self.forget_gateway(&gone);
            self.counts.reclaim(&gone);
        }
        let held: Vec<String> = self
            .holds
            .iter()
            .filter(|(_, until)| **until <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in held {
            self.holds.remove(&id);
            self.counts.reclaim(&hold_owner(&id));
        }
    }

    /// With nothing waiting or running in a pool nobody is ahead of anyone,
    /// and its order can go. That of a model set aside goes when nobody waits.
    fn drop_if_idle(&mut self, pool: &str) {
        let runs = self.counts.total(&pool_field(pool)) > 0;
        if !self.waits(pool) && (!runs || self.is_aside(pool)) {
            self.pools.remove(pool);
            self.starving.remove(pool);
            self.behind_others.retain(|(p, _)| p != pool);
        }
    }

    /// Forget the order: every place, offer and standing, but not who holds
    /// what. Slots on offer are freed when their time is up.
    fn wipe(&mut self) {
        self.mixed = false;
        self.algorithm = None;
        self.lines.clear();
        self.starving
            .retain(|pool, _| !self.pools.contains_key(pool));
        self.pools.clear();
        self.waits.clear();
        self.voided.clear();
        self.offers.clear();
        self.hold_tickets.clear();
        self.at_ceiling = Default::default();
        self.behind_others.clear();
        self.beat_at.clear();
        self.due.clear();
        self.outside.clear();
        self.outside_too_many = false;
        self.aside.clear();
        self.pokes.clear();
    }
}

/// The counts a report of holdings stands for.
fn reported(holdings: &[PoolHoldings]) -> Vec<(String, usize)> {
    let mut fields = Vec::new();
    let all = holdings.iter().map(|h| h.in_flight).sum();
    fields.push((GLOBAL_FIELD.to_string(), all));
    for h in holdings {
        fields.push((pool_field(&h.pool), h.slots));
        if h.is_background() {
            fields.push((requests_field(&h.pool), h.in_flight));
        }
        fields.extend(
            h.tenants
                .iter()
                .map(|(t, n)| (tenant_field(&h.pool, t), *n)),
        );
        fields.extend(h.keys.iter().map(|(k, n)| (key_field(&h.pool, k), *n)));
    }
    fields.retain(|(_, n)| *n > 0);
    fields
}

mod dump;
#[cfg(test)]
mod tests;
