//! What a pool knows of the cluster's order: which of its waiting requests
//! stand in line there and under which ticket, what the requests running
//! here were billed there, and how it goes on when the order that decides
//! changes, from its own to the cluster's or back.
//!
//! The pool's own order goes on beside the cluster's. It is what decides
//! while this replica is alone or the backend is away, and it is what the
//! views show. A request has one bill in each; [`Pool::adopt_copy`] and
//! [`Pool::standings`] carry the standings over without counting one twice.

use std::collections::BTreeMap;

use super::*;
use crate::cluster::{OrderConfig, OrderCounts, OrderGrant, OrderUsage, OrderWaiter};
use crate::order::{OrderSeed, SeedGroup, SeedKey, SeedTenant};
use crate::shared::ORDER_BATCH;

/// Where a waiting request stands in the cluster's line, as far as this
/// replica knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stand {
    /// Not in line. It was in this one before; 0: in none.
    Out(u64),
    /// Its arrival is on the way.
    Sent,
    In(u64),
}

/// A waiting request's place in the cluster's line. Two requests of one key
/// may trade theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ticket {
    /// This replica's number for it; 0: none.
    pub(crate) id: u64,
    pub(crate) stand: Stand,
    /// The slots it was sent for.
    slots: usize,
}

impl Ticket {
    pub(crate) const NONE: Ticket = Ticket {
        id: 0,
        stand: Stand::Out(0),
        slots: 0,
    };

    fn in_line(&self) -> bool {
        !matches!(self.stand, Stand::Out(_))
    }
}

/// A request the cluster's order gave its slot.
#[derive(Debug, Clone)]
pub(crate) struct Given {
    /// Whom the slot counts for there. The key may have moved here since.
    pub(crate) tenant: Uuid,
    pub(crate) charged: Charged,
    /// The cluster's time when this replica heard of it.
    pub(crate) at: u64,
}

/// A request that runs here.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub(crate) tenant: Uuid,
    pub(crate) key: Uuid,
    pub(crate) slots: usize,
    /// Its bill in the pool's own order as that is now.
    pub(crate) charged: Charged,
    pub(crate) given: Option<Given>,
}

/// A request that ended while the cluster's order was in charge.
#[derive(Debug, Clone)]
struct Ended {
    tenant: Uuid,
    key: Uuid,
    bill: f64,
    estimate: f64,
    given: Option<(u64, u64)>,
    /// The cluster's time when it had settled the bill; not known before the
    /// call is answered.
    settled: Option<u64>,
}

/// Who waits for a pool in the cluster's order, on whichever replica, and how
/// long requests hold their places there.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClusterQueue {
    pub(crate) waiting: usize,
    pub(crate) waiting_keys: usize,
    pub(crate) mean_hold: Option<Duration>,
}

impl ClusterQueue {
    pub(crate) fn of(counts: &OrderCounts) -> Self {
        ClusterQueue {
            waiting: counts.waiting,
            waiting_keys: counts.waiting_keys,
            mean_hold: mean_hold(counts.hold_ms, counts.holds),
        }
    }
}

/// Requests that ended since the last copy, at most.
const MAX_ENDED: usize = 4_096;
/// Tenants and keys asked for in one copy, together.
const MAX_COPIED: usize = 1_000;

/// The pool's side of the cluster's order.
#[derive(Default)]
pub(crate) struct Line {
    /// Whether runs are kept account of: only with the shared order
    /// configured, so that nobody else pays for it.
    pub(crate) keeps_runs: bool,
    runs: HashMap<u64, Run>,
    /// The key of every ticket.
    tickets: HashMap<u64, Uuid>,
    /// Who is to be sent, in this order. Some may be in line already, or
    /// gone.
    unsent: VecDeque<(Uuid, u64)>,
    /// Somebody among them is to be sent now. Otherwise they wait until
    /// there are enough for one call: see [`Pool::hurry`].
    urgent: bool,
    /// Requests that stand in line, by key.
    standing: HashMap<Uuid, usize>,
    /// The slots that requests in line, or on their way there, ask for.
    slots: usize,
    /// Requests that left and whose place is to be given up.
    pub(crate) leaving: Vec<u64>,
    /// The cluster has yet to hear how far ahead who is here.
    pub(crate) seeding: bool,
    /// The limits as last sent.
    pub(crate) sent: Option<OrderConfig>,
    /// The cluster's queue, as last heard of while its order decides.
    pub(crate) queue: Option<ClusterQueue>,
    /// How things stood in the cluster's order a moment ago, and what ended
    /// here since, by the call that said so.
    copy: Option<OrderUsage>,
    ended: BTreeMap<u64, Ended>,
}

impl Line {
    fn steps_out(&mut self, key: &Uuid) {
        if let Some(n) = self.standing.get_mut(key) {
            *n -= 1;
            if *n == 0 {
                self.standing.remove(key);
            }
        }
    }
}

impl Pool {
    // ---- in line ------------------------------------------------------------

    /// How many of the waiting requests of `key` do not stand in the
    /// cluster's line, which knows nothing of them yet.
    pub(crate) fn unlined(&self, key: &Uuid, waiting: usize) -> usize {
        waiting.saturating_sub(self.line.standing.get(key).copied().unwrap_or(0))
    }

    /// The pool's limits as the cluster's order takes them.
    pub(crate) fn order_config(&self, ceiling: usize) -> OrderConfig {
        let background = self.key.is_background();
        let share = |cap: usize| {
            if background {
                background_cap(cap, self.share)
            } else {
                cap
            }
        };
        OrderConfig {
            cap: share(self.configured_cap),
            model_cap: self.configured_cap,
            floor: self.floor_at(self.configured_cap),
            global_cap: ceiling,
            global_share: share(ceiling),
        }
    }

    /// The new request of `key` gets a ticket and is to be sent. It need not
    /// be the last in the queue, which goes by when they were made.
    pub(crate) fn enlist(&mut self, key: Uuid, id: u64) {
        let owner = self.key_owner(&key, key);
        let queue = self.queues.get_mut(&owner);
        let queue = queue.and_then(|q| q.keys.get_mut(&key));
        let new = queue.and_then(|q| q.iter_mut().rev().find(|w| w.ticket.id == 0));
        let Some(w) = new else {
            return;
        };
        w.ticket = Ticket { id, ..Ticket::NONE };
        let for_session = w.session.is_some() && self.affinity.holds_on();
        self.line.tickets.insert(id, key);
        self.line.unsent.push_back((key, id));
        // Those of a background pool may wait for long until its servers have
        // room, and most of them have gone by then.
        if self.line.unsent.len() > (2 * self.queued_total).max(ORDER_BATCH) {
            let tickets = &self.line.tickets;
            self.line.unsent.retain(|(_, id)| tickets.contains_key(id));
        }
        if for_session {
            self.line.urgent = true;
        }
        self.hurry(&key);
    }

    /// Whether the unsent requests of `key` have to be sent now. They need
    /// not while older ones of the same key stand in line, which are served
    /// before them whatever comes free: as many as run here, so that the
    /// line does not run dry when all of those end at once. What gathers
    /// meanwhile goes with one call, and says how long it has waited.
    fn hurry(&mut self, key: &Uuid) {
        let running = self.order.keys.get(key).map_or(0, |k| k.running);
        let standing = self.line.standing.get(key).copied().unwrap_or(0);
        if standing < running.max(1) {
            self.line.urgent = true;
        }
    }

    /// Whoever is unsent is to be sent now.
    pub(crate) fn hurry_all(&mut self) {
        self.line.urgent = !self.line.unsent.is_empty();
    }

    /// Everyone waiting is to be sent, the first of each key before the
    /// second of any. Those without a ticket get one, from `next_id` on.
    pub(crate) fn enlist_all(&mut self, next_id: &mut u64) {
        let mut all: Vec<(usize, Place, Uuid, u64)> = Vec::new();
        for (key, queue) in self.queues.values_mut().flat_map(|q| &mut q.keys) {
            for (rank, w) in queue.iter_mut().enumerate() {
                if w.ticket.id == 0 {
                    w.ticket.id = *next_id;
                    *next_id += 1;
                    self.line.tickets.insert(w.ticket.id, *key);
                }
                w.ticket.stand = Stand::Out(match w.ticket.stand {
                    Stand::Out(line) | Stand::In(line) => line,
                    Stand::Sent => 0,
                });
                all.push((rank, w.place, *key, w.ticket.id));
            }
        }
        all.sort_unstable();
        self.line.unsent = all.into_iter().map(|(_, _, key, id)| (key, id)).collect();
        self.line.urgent = !self.line.unsent.is_empty();
        self.line.standing.clear();
        self.line.slots = 0;
        self.line.leaving.clear();
        self.line.seeding = false;
    }

    /// The cluster's order is no longer asked: nobody stands in it.
    pub(crate) fn leave_line(&mut self) {
        for w in self
            .queues
            .values_mut()
            .flat_map(|q| q.keys.values_mut())
            .flatten()
        {
            w.ticket = Ticket::NONE;
        }
        let Line {
            keeps_runs, runs, ..
        } = std::mem::take(&mut self.line);
        self.line.keeps_runs = keeps_runs;
        self.line.runs = runs;
    }

    /// Those in another line than `line` are no longer in any.
    pub(crate) fn line_changed(&mut self, line: u64) {
        for (key, queue) in self.queues.values_mut().flat_map(|q| &mut q.keys) {
            for w in queue {
                if let Stand::In(old) = w.ticket.stand {
                    if old != line {
                        w.ticket.stand = Stand::Out(old);
                        self.line.slots -= w.ticket.slots;
                        self.line.steps_out(key);
                        self.line.unsent.push_back((*key, w.ticket.id));
                        self.line.urgent = true;
                    }
                }
            }
        }
    }

    /// Whether there is somebody to send now. A background pool sends as
    /// its model's servers have room, not by who waits.
    pub(crate) fn to_send(&self) -> bool {
        let unsent = self.line.unsent.len();
        unsent > 0 && (self.line.urgent || unsent >= ORDER_BATCH || self.server_room.is_some())
    }

    /// Whether nothing but a call holds up those to be sent: a background
    /// pool may have to wait for room on its model's servers.
    pub(crate) fn could_send(&self) -> bool {
        self.to_send() && self.server_room.is_none_or(|r| self.line.slots < r.left)
    }

    /// The next requests to send, at most `most`. A background pool sends no
    /// more than its model's servers have room for, and those first who have
    /// had the least here.
    pub(crate) fn next_arrivals(&mut self, most: usize, now: Instant) -> Vec<OrderWaiter> {
        if self.server_room.is_some() {
            return self.next_within_room(most, now);
        }
        let mut waiters = Vec::new();
        while waiters.len() < most {
            let Some((key, id)) = self.line.unsent.pop_front() else {
                break;
            };
            waiters.extend(self.send_waiter(key, id, now));
        }
        self.line.urgent &= !self.line.unsent.is_empty();
        waiters
    }

    fn next_within_room(&mut self, most: usize, now: Instant) -> Vec<OrderWaiter> {
        let left = self.server_room.map_or(0, |room| room.left);
        if self.line.slots >= left {
            return Vec::new();
        }
        // What each group, tenant and key would stand at with those in line
        // served.
        let mut ahead: HashMap<Uuid, f64> = HashMap::new();
        let mut groups: HashMap<GroupId, f64> = HashMap::new();
        let mut first: HashMap<Uuid, (Uuid, u64)> = HashMap::new();
        for (tenant, queue) in &self.queues {
            for (key, queue) in &queue.keys {
                for w in queue.iter().filter(|w| !w.respond.is_closed()) {
                    if w.ticket.in_line() {
                        let cost = f64::from(w.cost);
                        *ahead.entry(*tenant).or_default() += cost;
                        *ahead.entry(*key).or_default() += cost;
                        let group = self.order.tenants[tenant].group.clone();
                        *groups.entry(group).or_default() += cost;
                    } else {
                        first.entry(*key).or_insert((*tenant, w.ticket.id));
                    }
                }
            }
        }
        let mut waiters = Vec::new();
        while waiters.len() < most && self.line.slots < left {
            let standing = |tenant: &Uuid, key: &Uuid| {
                let (t, k) = (&self.order.tenants[tenant], &self.order.keys[key]);
                let g = &self.order.groups[&t.group];
                let group = match self.algorithm {
                    FairshareAlgorithm::Weighted => 0.0,
                    FairshareAlgorithm::Hierarchical => {
                        self.order.group_at(g)[0]
                            + groups.get(&t.group).unwrap_or(&0.0) / g.weight as f64
                    }
                };
                let of = |id, weight: i64| ahead.get(id).unwrap_or(&0.0) / weight as f64;
                [
                    group,
                    self.order.tenant_at(t) + of(tenant, t.weight),
                    self.order.key_at(k) + of(key, k.weight),
                ]
            };
            let next = first
                .iter()
                .map(|(key, (tenant, id))| (standing(tenant, key), *id, *tenant, *key))
                .min_by(|a, b| {
                    let by = a.0.iter().zip(&b.0).map(|(a, b)| a.total_cmp(b));
                    by.fold(std::cmp::Ordering::Equal, |so_far, by| so_far.then(by))
                        .then(a.1.cmp(&b.1))
                });
            let Some((_, id, tenant, key)) = next else {
                self.line.unsent.clear();
                break;
            };
            let slots = self.find(tenant, key, id).map_or(1, |at| {
                self.slots_for(self.queues[&tenant].keys[&key][at].slots)
            });
            // One bigger than the room runs alone or waits.
            if self.line.slots + slots > left && (self.line.slots > 0 || self.slots > 0) {
                break;
            }
            first.remove(&key);
            let Some(w) = self.send_waiter(key, id, now) else {
                continue;
            };
            *ahead.entry(tenant).or_default() += w.cost;
            *ahead.entry(key).or_default() += w.cost;
            let group = self.order.tenants[&tenant].group.clone();
            *groups.entry(group).or_default() += w.cost;
            waiters.push(w);
            let next = self.queues[&tenant].keys[&key]
                .iter()
                .find(|w| !w.ticket.in_line() && !w.respond.is_closed());
            if let Some(next) = next {
                first.insert(key, (tenant, next.ticket.id));
            }
        }
        waiters
    }

    /// The model's servers have less room than this pool has slots asked
    /// for: the last in line step back. Each gets a new ticket, from `next_id`
    /// on: the call that takes the old one out of the line may arrive after
    /// the one that puts the request in again.
    pub(crate) fn step_back(&mut self, next_id: &mut u64) {
        let left = self.server_room.map_or(usize::MAX, |room| room.left);
        if self.line.slots <= left {
            return;
        }
        let mut standing: Vec<(Place, Uuid, Uuid, u64)> = Vec::new();
        for (tenant, queue) in &self.queues {
            for (key, queue) in &queue.keys {
                // One whose arrival is on the way stays: the answer tells.
                let in_line = |w: &&Waiter| matches!(w.ticket.stand, Stand::In(_));
                for w in queue.iter().filter(in_line) {
                    standing.push((w.place, *tenant, *key, w.ticket.id));
                }
            }
        }
        standing.sort_unstable();
        while self.line.slots > left {
            let Some((_, tenant, key, id)) = standing.pop() else {
                break;
            };
            if standing.is_empty() && self.slots == 0 && left > 0 {
                break;
            }
            let at = self.find(tenant, key, id).expect("just seen");
            let queue = self.queues.get_mut(&tenant).expect("just seen");
            let w = &mut queue.keys.get_mut(&key).expect("just seen")[at];
            w.ticket.stand = Stand::Out(0);
            w.ticket.id = *next_id;
            *next_id += 1;
            self.line.slots -= w.ticket.slots;
            self.line.steps_out(&key);
            self.line.tickets.remove(&id);
            self.line.tickets.insert(w.ticket.id, key);
            self.line.leaving.push(id);
            self.line.unsent.push_front((key, w.ticket.id));
        }
    }

    /// What there is of an idle pool that there should not be.
    #[cfg(test)]
    pub(crate) fn leftovers(&self) -> Vec<String> {
        let l = &self.line;
        let counts = [
            ("runs", l.runs.len()),
            ("tickets", l.tickets.len()),
            ("unsent", l.unsent.len()),
            ("standing", l.standing.len()),
            ("slots in line", l.slots),
            ("leaving", l.leaving.len()),
            ("seeding", usize::from(l.seeding)),
            ("ended", l.ended.len()),
            ("queued", self.queued_total),
            ("in flight", self.in_flight),
            ("slots", self.slots),
            ("pending", self.pending.len()),
        ];
        let left = counts.iter().filter(|(_, n)| *n > 0);
        left.map(|(what, n)| format!("{}: {n} {what}", self.key.slot_id()))
            .collect()
    }

    fn find(&self, tenant: Uuid, key: Uuid, id: u64) -> Option<usize> {
        let queue = self.queues.get(&tenant)?.keys.get(&key)?;
        queue.iter().position(|w| w.ticket.id == id)
    }

    /// The request with ticket `id`, unless it is in line, is gone or its
    /// caller has.
    fn send_waiter(&mut self, key: Uuid, id: u64, now: Instant) -> Option<OrderWaiter> {
        let tenant = self.key_owner(&key, key);
        let at = self.find(tenant, key, id)?;
        let (t, k) = (self.order.tenant(&tenant)?, self.order.keys.get(&key)?);
        let g = &self.order.groups[&t.group];
        let w = &self.queues[&tenant].keys[&key][at];
        let Stand::Out(line) = w.ticket.stand else {
            return None;
        };
        if w.respond.is_closed() {
            return None;
        }
        let session = w.session.as_deref().filter(|_| self.affinity.holds_on());
        let slots = self.slots_for(w.slots);
        let waiter = OrderWaiter {
            id,
            line,
            age_ms: now.saturating_duration_since(w.enqueued).as_millis() as u64,
            cost: f64::from(w.cost),
            slots,
            group: t.group.to_string(),
            group_weight: g.weight,
            tenant,
            tenant_weight: t.weight,
            tenant_cap: t.cap,
            key,
            key_weight: k.weight,
            key_cap: k.cap,
            hold: session
                .filter(|_| slots == 1)
                .map(|session| hold_id(&self.key, session)),
        };
        let queue = self.queues.get_mut(&tenant).expect("just seen");
        let w = &mut queue.keys.get_mut(&key).expect("just seen")[at];
        w.ticket.stand = Stand::Sent;
        w.ticket.slots = slots;
        self.line.slots += slots;
        Some(waiter)
    }

    /// These requests stand in `line` now, unless they were served or have
    /// gone: the latter are to leave it.
    pub(crate) fn lined_up(&mut self, ids: &[u64], line: u64) {
        for id in ids {
            let Some(key) = self.line.tickets.get(id).copied() else {
                self.line.leaving.push(*id);
                continue;
            };
            let tenant = self.key_owner(&key, key);
            let Some(at) = self.find(tenant, key, *id) else {
                continue;
            };
            let queue = self.queues.get_mut(&tenant).expect("just seen");
            let w = &mut queue.keys.get_mut(&key).expect("just seen")[at];
            if w.ticket.stand == Stand::Sent {
                w.ticket.stand = Stand::In(line);
                *self.line.standing.entry(key).or_default() += 1;
            }
        }
    }

    /// A request with `ticket` waits no more. `gone`: nobody serves it, so
    /// its place is to be given up.
    pub(super) fn drop_ticket(&mut self, ticket: Ticket, gone: bool) {
        if ticket.id == 0 {
            return;
        }
        let key = self.line.tickets.remove(&ticket.id);
        if ticket.in_line() {
            self.line.slots -= ticket.slots;
        }
        if let (Some(key), Stand::In(_)) = (key, ticket.stand) {
            self.line.steps_out(&key);
            // More than a few are sent anyway.
            let unsent = &self.line.unsent;
            if unsent.len() < ORDER_BATCH && unsent.iter().any(|(k, _)| *k == key) {
                self.hurry(&key);
            }
        }
        // One whose arrival is on the way leaves when that is answered.
        if gone && matches!(ticket.stand, Stand::In(_)) {
            self.line.leaving.push(ticket.id);
        }
    }

    // ---- served -------------------------------------------------------------

    /// The cluster gave a slot to one of this pool's requests: give it to
    /// the one that should go now, which is that one or another of its key.
    /// `arriving`: it was free as soon as the request asked. `false`: nobody
    /// is there for it.
    pub(crate) fn serve_given(&mut self, given: &OrderGrant, now: u64, arriving: bool) -> bool {
        let Some(key) = self.line.tickets.get(&given.id).copied() else {
            return false;
        };
        let tenant = self.key_owner(&key, key);
        let Some(own) = self.find(tenant, key, given.id) else {
            return false;
        };
        let queue = &self.queues[&tenant].keys[&key];
        if queue[own].respond.is_closed() {
            let waiter = self.take_waiter(tenant, key, own);
            self.drop_ticket(waiter.ticket, false);
            self.order.leave(key, waiter.place);
            return false;
        }
        let mut at = self.affinity.pick(
            queue
                .iter()
                .map(|w| (w.session.as_deref(), w.enqueued, w.passed)),
            Instant::now(),
        );
        let picked = &queue[at];
        if picked.respond.is_closed() || self.slots_for(picked.slots) != given.slots {
            at = own;
        }
        if at != own {
            let queue = self.queues.get_mut(&tenant).expect("just seen");
            let queue = queue.keys.get_mut(&key).expect("just seen");
            let ticket = queue[own].ticket;
            queue[own].ticket = std::mem::replace(&mut queue[at].ticket, ticket);
        }
        let mut waiter = self.take_waiter(tenant, key, at);
        self.drop_ticket(waiter.ticket, false);
        waiter.slots = given.slots;
        self.take_slots(given.slots);
        let cost = f64::from(waiter.cost);
        let charged = self.order.serve(key, waiter.place, cost, false);
        let admission = if arriving && waiter.fast {
            Admission::Fast
        } else {
            Admission::Queued
        };
        let waited = waiter.enqueued.elapsed();
        let mut grant = Grant::new(tenant, key, waiter.session, at > 0)
            .holding(given.slots)
            .billed(Some(charged));
        grant.given = Some(Given {
            tenant: given.tenant,
            charged: given.charged.clone(),
            at: now,
        });
        self.send(grant, waiter.respond, admission, waited);
        true
    }

    /// Note that a request runs, for a pool that keeps account of it; the
    /// number its permit carries.
    pub(super) fn begin_run(&mut self, grant: &mut Grant) -> u64 {
        if !self.line.keeps_runs {
            return 0;
        }
        let Some(charged) = grant.charged.clone() else {
            return 0;
        };
        self.places += 1;
        let run = Run {
            tenant: grant.tenant,
            key: grant.key,
            slots: grant.slots,
            charged,
            given: grant.given.take(),
        };
        self.line.runs.insert(self.places, run);
        self.places
    }

    pub(crate) fn end_run(&mut self, run: u64) -> Option<Run> {
        self.line.runs.remove(&run)
    }

    /// Of what [`Pool::holdings`] says, the slots that count for another
    /// tenant in the cluster, by whom they count for here.
    pub(crate) fn given_to_others(&self) -> impl Iterator<Item = (Uuid, Uuid)> + '_ {
        self.line.runs.values().filter_map(|run| {
            let given = run.given.as_ref()?;
            (given.tenant != run.tenant).then_some((run.tenant, given.tenant))
        })
    }

    // ---- from one order to the other ----------------------------------------

    /// How far ahead who is in this pool's own order, for the cluster's to
    /// start from. Without what the requests running here were billed so
    /// far: the cluster bills each in full when it ends.
    pub(crate) fn standings(&self) -> OrderSeed {
        let known = known(&self.order);
        let mut seed = leads(&known, self.algorithm);
        let mut billed: HashMap<Uuid, f64> = HashMap::new();
        let mut of_group: HashMap<&str, f64> = HashMap::new();
        for run in self.line.runs.values() {
            let [group, tenant, key] = run.charged.weights.map(|w| run.charged.cost / w);
            *of_group.entry(&run.charged.group.0).or_default() += group;
            *billed.entry(run.tenant).or_default() += tenant;
            *billed.entry(run.key).or_default() += key;
        }
        for g in &mut seed.groups {
            g.lead -= of_group.get(g.name.as_str()).unwrap_or(&0.0);
        }
        for t in &mut seed.tenants {
            t.lead -= billed.get(&t.id).unwrap_or(&0.0);
        }
        for k in &mut seed.keys {
            k.lead -= billed.get(&k.id).unwrap_or(&0.0);
        }
        // Whoever is level starts there anyway.
        seed.keys.retain(|k| k.lead > 0.0);
        seed.keys.sort_by(|a, b| b.lead.total_cmp(&a.lead));
        seed.keys.truncate(MAX_COPIED / 2);
        let owners: HashSet<Uuid> = seed.keys.iter().map(|k| k.tenant).collect();
        seed.tenants
            .retain(|t| t.lead > 0.0 || owners.contains(&t.id));
        seed.tenants.sort_by(|a, b| {
            let named = owners.contains(&b.id).cmp(&owners.contains(&a.id));
            named.then(b.lead.total_cmp(&a.lead))
        });
        seed.tenants.truncate(MAX_COPIED / 2);
        let groups: HashSet<&str> = seed.tenants.iter().map(|t| t.group.as_str()).collect();
        seed.groups
            .retain(|g| g.lead > 0.0 || groups.contains(g.name.as_str()));
        for lead in seed
            .groups
            .iter_mut()
            .map(|g| &mut g.lead)
            .chain(seed.tenants.iter_mut().map(|t| &mut t.lead))
        {
            *lead = lead.max(0.0);
        }
        seed
    }

    /// Whom to ask the cluster about: who waits or runs here first.
    pub(crate) fn members(&self) -> (Vec<Uuid>, Vec<Uuid>) {
        let mut tenants: Vec<(bool, Uuid)> = self
            .tenants()
            .map(|(id, t)| (!t.is_active(), *id))
            .collect();
        let of_keys = |(id, k): (&Uuid, &order::Key)| (k.running + k.waiting() == 0, *id);
        let mut keys: Vec<(bool, Uuid)> = self.order.keys.iter().map(of_keys).collect();
        for ids in [&mut tenants, &mut keys] {
            ids.sort_unstable();
            ids.truncate(MAX_COPIED / 2);
        }
        let ids = |of: Vec<(bool, Uuid)>| of.into_iter().map(|(_, id)| id).collect();
        (ids(tenants), ids(keys))
    }

    pub(crate) fn set_copy(&mut self, copy: OrderUsage) {
        // A request that ended while the copy was made is in it or not by
        // the cluster's clock.
        self.line
            .ended
            .retain(|_, e| e.settled.is_none_or(|at| at > copy.now));
        self.line.copy = Some(copy);
    }

    /// The end of `run` is told under the number `id`.
    pub(crate) fn note_ended(&mut self, id: u64, run: &Run, bill: f64) {
        if self.line.ended.len() >= MAX_ENDED {
            self.line.ended.pop_first();
        }
        let given = run.given.as_ref();
        let ended = Ended {
            tenant: run.tenant,
            key: run.key,
            bill,
            estimate: given.map_or(0.0, |g| g.charged.cost),
            given: given.map(|g| (g.charged.ledger, g.at)),
            settled: None,
        };
        self.line.ended.insert(id, ended);
    }

    pub(crate) fn note_settled(&mut self, id: u64, at: u64) {
        if let Some(e) = self.line.ended.get_mut(&id) {
            e.settled = Some(at);
        }
    }

    /// Go on from the cluster's standings as last heard, with what happened
    /// here since. The pool's own knew only what ran here. Without a copy it
    /// goes on as it is.
    pub(crate) fn adopt_copy(&mut self) {
        let Some(copy) = self.line.copy.take().filter(|c| c.ledger != 0) else {
            return;
        };
        let ended = std::mem::take(&mut self.line.ended);
        let new = Self::new_order(self.algorithm, self.divisor);
        let old = std::mem::replace(&mut self.order, new);

        let enter = |order: &mut PoolOrder, id: &Uuid| {
            let k = &old.keys[id];
            let t = old.tenant(&k.tenant).expect("a key has a tenant");
            let member = Member {
                group: &t.group,
                group_weight: old.groups[&t.group].weight,
                tenant: k.tenant,
                tenant_weight: t.weight,
                tenant_cap: t.cap,
                key: *id,
                key_weight: k.weight,
                key_cap: k.cap,
                end_user: k.end_user.as_ref(),
            };
            order.meta_running(&member, [t.running, k.running]);
        };
        let mut keys: Vec<(u64, &Uuid)> = old.keys.iter().map(|(id, k)| (k.seq, id)).collect();
        keys.sort_unstable();
        for (_, id) in keys {
            enter(&mut self.order, id);
        }
        let mut seed = leads(&copy, self.algorithm);
        // Those that run here under a tenant without a key now, too.
        for (id, t) in old.tenants.iter().filter(|(_, t)| t.running > 0) {
            if !seed.tenants.iter().any(|s| s.id == *id) {
                seed.tenants.push(SeedTenant {
                    id: *id,
                    group: t.group.to_string(),
                    weight: t.weight,
                    cap: t.cap,
                    lead: 0.0,
                });
            }
            if !seed.groups.iter().any(|g| *g.name == *t.group) {
                seed.groups.push(SeedGroup {
                    name: t.group.to_string(),
                    weight: old.groups[&t.group].weight,
                    lead: 0.0,
                });
            }
        }
        for t in &mut seed.tenants {
            t.cap = old.tenant(&t.id).map_or(0, |t| t.cap);
        }
        for k in &mut seed.keys {
            k.cap = old.keys.get(&k.id).map_or(0, |k| k.cap);
        }
        let running = |id: &Uuid, tenant: bool| {
            if tenant {
                old.tenants.get(id).map_or(0, |t| t.running)
            } else {
                old.keys.get(id).map_or(0, |k| k.running)
            }
        };
        self.order.seed(&seed, &running);

        let mut waiting: Vec<(Place, Uuid)> = Vec::new();
        for (key, queue) in self.queues.values().flat_map(|q| &q.keys) {
            waiting.extend(queue.iter().map(|w| (w.place, *key)));
        }
        waiting.sort_unstable();
        for (place, key) in waiting {
            // Whoever is level and runs nothing was forgotten again.
            enter(&mut self.order, &key);
            self.order.enqueue(key, place);
        }

        if copy.rate[1] > 0.0 {
            [self.settled_cost, self.settled_ms] = copy.rate;
        }
        let in_copy = |given: Option<(u64, u64)>| {
            given.is_some_and(|(l, at)| l == copy.ledger && at <= copy.now)
        };
        for e in ended.values() {
            if e.settled.is_none_or(|at| at > copy.now) {
                let there = if in_copy(e.given) { e.estimate } else { 0.0 };
                self.order.bill(e.tenant, e.key, e.bill - there);
            }
        }
        let mut runs: Vec<(&u64, &mut Run)> = self.line.runs.iter_mut().collect();
        runs.sort_unstable_by_key(|(id, _)| **id);
        for (_, run) in runs {
            let there = in_copy(run.given.as_ref().map(|g| (g.charged.ledger, g.at)));
            let estimate = run.charged.cost;
            if let Some(charged) = charged_now(&self.order, run.tenant, run.key, estimate) {
                run.charged = charged;
                if !there {
                    self.order.settle(&run.charged, estimate);
                }
            }
        }
        // Every key known before was entered again, also those that were only
        // kept for a lead which the cluster has forgotten.
        self.order.forget_everyone_idle();
    }

    /// The pool is idle: nothing of the cluster's order is worth keeping.
    pub(super) fn forget_copy(&mut self) {
        self.line.copy = None;
        self.line.ended.clear();
    }
}

/// A bill of `cost` to `tenant` and `key` as they stand in `order` now.
fn charged_now(order: &PoolOrder, tenant: Uuid, key: Uuid, cost: f64) -> Option<Charged> {
    let t = order.tenant(&tenant)?;
    let g = &order.groups[&t.group];
    let k = order.keys.get(&key).filter(|k| k.tenant == tenant);
    let weight = |weight: i64| weight as f64;
    Some(Charged {
        ledger: order.ledger(),
        group: (t.group.clone(), g.seq),
        tenant: (tenant, t.seq),
        // No record has turn 0.
        key: (key, k.map_or(0, |k| k.seq)),
        weights: [
            weight(g.weight),
            weight(t.weight),
            k.map_or(1.0, |k| weight(k.weight)),
        ],
        cost,
    })
}

/// Everyone in `order`, as the cluster's order tells of its own.
fn known(order: &PoolOrder) -> OrderUsage {
    use crate::cluster::{GroupUsage, KeyUsage, TenantUsage};
    let [group_clock, clock] = order.clocks();
    let groups = order.groups.iter().map(|(name, g)| {
        let [standing, clock] = order.group_at(g);
        GroupUsage {
            name: name.to_string(),
            weight: g.weight,
            standing,
            clock,
            waiting: g.waiting,
            running: g.running,
        }
    });
    let tenants = order.tenants.iter().chain(&order.quiet);
    let tenants = tenants.map(|(id, t)| TenantUsage {
        id: *id,
        group: t.group.to_string(),
        weight: t.weight,
        standing: order.tenant_at(t),
        key_clock: t.key_clock,
        waiting: t.waiting,
        running: t.running,
    });
    let keys = order.keys.iter().map(|(id, k)| KeyUsage {
        id: *id,
        tenant: k.tenant,
        weight: k.weight,
        standing: order.key_at(k),
        waiting: k.waiting(),
        running: k.running,
    });
    OrderUsage {
        ledger: order.ledger(),
        group_clock,
        clock,
        groups: groups.collect(),
        tenants: tenants.collect(),
        keys: keys.collect(),
        ..OrderUsage::default()
    }
}

/// How far each stands above the level of its scope: the clock, or the
/// lowest who waits.
fn leads(of: &OrderUsage, algorithm: FairshareAlgorithm) -> OrderSeed {
    let level = |clock: f64, waiting: &mut dyn Iterator<Item = f64>| waiting.fold(clock, f64::min);
    let mut waiting = of.groups.iter().filter(|g| g.waiting > 0);
    let group_level = level(of.group_clock, &mut waiting.by_ref().map(|g| g.standing));
    // The weighted algorithm has one scope for all tenants.
    let scope = |group: &str| match algorithm {
        FairshareAlgorithm::Weighted => String::new(),
        FairshareAlgorithm::Hierarchical => group.to_string(),
    };
    let mut levels: HashMap<String, f64> = match algorithm {
        FairshareAlgorithm::Weighted => HashMap::from([(String::new(), of.clock)]),
        FairshareAlgorithm::Hierarchical => {
            let clocks = of.groups.iter().map(|g| (g.name.clone(), g.clock));
            clocks.collect()
        }
    };
    let mut key_levels: HashMap<Uuid, f64> = HashMap::new();
    for t in &of.tenants {
        key_levels.insert(t.id, t.key_clock);
        if let Some(level) = levels.get_mut(&scope(&t.group)).filter(|_| t.waiting > 0) {
            *level = level.min(t.standing);
        }
    }
    for k in of.keys.iter().filter(|k| k.waiting > 0) {
        if let Some(level) = key_levels.get_mut(&k.tenant) {
            *level = level.min(k.standing);
        }
    }
    let lead = |standing: f64, level: Option<&f64>| {
        let lead = standing - level.copied().unwrap_or(standing);
        lead.max(0.0)
    };
    OrderSeed {
        groups: of
            .groups
            .iter()
            .map(|g| SeedGroup {
                name: g.name.clone(),
                weight: g.weight,
                lead: lead(g.standing, Some(&group_level)),
            })
            .collect(),
        tenants: of
            .tenants
            .iter()
            .map(|t| SeedTenant {
                id: t.id,
                group: t.group.clone(),
                weight: t.weight,
                cap: 0,
                lead: lead(t.standing, levels.get(&scope(&t.group))),
            })
            .collect(),
        keys: of
            .keys
            .iter()
            .filter(|k| key_levels.contains_key(&k.tenant))
            .map(|k| SeedKey {
                id: k.id,
                tenant: k.tenant,
                weight: k.weight,
                cap: 0,
                lead: lead(k.standing, key_levels.get(&k.tenant)),
            })
            .collect(),
    }
}
