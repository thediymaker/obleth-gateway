//! Shared mode with one order for the whole cluster ([`crate::cluster`]):
//! this replica sends its waiting requests there and starts those it is
//! given a slot for, instead of choosing among its own and asking for one.
//!
//! The scheduler never waits for an answer. It goes on with what it knows
//! and sends, and an answer comes back as a [`Ctl::OrderDone`].
//!
//! # When it is not sure
//! A call without an answer may have been applied or not, now or later. None
//! is ever sent again. The replica reports what it really runs, under a
//! higher epoch, from which on everything sent under the old one is refused,
//! and then sends its waiting requests anew ([`Scheduler::start_over`]). A
//! release that was not answered is part of that: the report no longer
//! counts it. When starting over does not help, limits are enforced per
//! replica as in any outage of the backend.
//!
//! # In and out
//! The replica takes part while more than one replica is live and all of
//! them do ([`FairShare::set_fleet`]). Into and out of it leads a report of
//! what runs here, during which nothing is admitted, as into shared mode.

use super::*;
use crate::cluster::{OrderGrant, OrderRefusal, OrderRelease, OrderReply};
use crate::pool::Run;
use crate::shared::{OrderBy, OrderCall, OrderError, ORDER_BATCH};

/// While something waits here, offers are asked for this often, in ms, when
/// no poke came: at a time picked from the range, so that replicas do not
/// ask together. The second range is for a replica that hears no pokes.
const POLL_MS: std::ops::Range<u64> = 100..150;
const POLL_UNHEARD_MS: std::ops::Range<u64> = 20..40;
/// A call sent so recently has collected the offers too.
const JUST_CALLED: Duration = Duration::from_millis(75);
/// Answers in a row that something is left to do before it is asked less
/// eagerly, and the longest pause then.
const EAGER: u32 = 64;
const MAX_PAUSE_MS: u64 = 100;
/// How long held slots are withheld for a request that waited too long.
const STARVING_FOR: Duration = Duration::from_secs(1);
/// Starting over more often than this many times within that time is an
/// outage.
const MAX_DOUBTS: usize = 3;
const DOUBTS_WITHIN: Duration = Duration::from_secs(10);
/// Outages of an order that had come back each time, within that time, after
/// which it is taken to be more than the backend can do, and left.
const MAX_OUTAGES: usize = 3;
const OUTAGES_WITHIN: Duration = Duration::from_secs(60);
/// Failures of the order itself in one kind of call, in a row, after which
/// this replica leaves it, and by how much longer it stays out at most when
/// that repeats.
const MAX_FAULTS: u32 = 3;
const MAX_REST: u32 = 16;
/// How often the cluster's standings are read, to go on from without it.
const COPY_EVERY: Duration = Duration::from_secs(1);
/// Pools read at once.
const COPIES: usize = 16;
/// What runs here is reported anew every so many reconcile intervals, in
/// case a count has drifted. It moves everyone waiting to a new line, so
/// while anyone waits it is put off, up to the second.
const REPORT_EVERY: u32 = 12;
const REPORT_AT_LAST: u32 = 60;
/// Epochs are numbers in Lua, exact below 2^53.
const MAX_EPOCH: u64 = (1 << 53) - 1;
/// Tries to get above the epoch the backend knows, each eight times as far:
/// enough for a clock that went back by years.
const MAX_JUMPS: u32 = 12;

/// What a call was about, for its answer.
#[derive(Debug, Clone)]
enum Asked {
    Arrive { pool: PoolKey, ids: Vec<u64> },
    Release { pool: PoolKey },
    Leave,
    Poll,
    Report,
    Seed { pool: PoolKey },
}

impl Asked {
    /// Which count of failures it goes into.
    fn kind(&self) -> usize {
        match self {
            Asked::Arrive { .. } => 0,
            Asked::Release { .. } => 1,
            Asked::Leave => 2,
            Asked::Poll => 3,
            Asked::Report => 4,
            Asked::Seed { .. } => 5,
        }
    }
}

struct Open {
    epoch: u64,
    sent: Instant,
    asked: Asked,
}

/// A finished request whose slot is to be given back.
pub(super) struct Finished {
    pub(super) run: Run,
    pub(super) end: OrderEnd,
    /// What its bill came to here.
    pub(super) bill: f64,
    /// Keep the slot for its session's next step; when the step arrived.
    pub(super) hold: Option<(SlotHold, Instant)>,
}

/// The scheduler's side of the cluster's order.
pub(super) struct OrderCtl {
    /// Whether this replica is configured to take part.
    wanted: bool,
    /// Every live replica takes part, as last heard.
    fleet: bool,
    /// The order decides here: a report went through, and every grant and
    /// release since went there.
    pub(super) on: bool,
    epoch: u64,
    /// The epoch was too low this many times in a row.
    jumps: u32,
    line: u64,
    muted_until: Option<Instant>,
    /// Calls not answered yet, by number.
    open: HashMap<u64, Open>,
    last_call: Option<Instant>,
    /// Pools with somebody to send.
    to_send: Vec<PoolKey>,
    listening: bool,
    polling: bool,
    poll_again: bool,
    /// Answers in a row that something is left to do.
    more: u32,
    next_poll: Option<Instant>,
    /// When to look for those who gave up waiting, and for those not sent
    /// yet. By a clock of its own: every poke puts the next poll off.
    next_look: Instant,
    /// Limits changed: tell the cluster with the next poll, now.
    new_limits: bool,
    /// Releases that wait for a report to go through, which still counts
    /// them.
    deferred: Vec<(PoolKey, Finished)>,
    /// The cluster's order may have started from nothing: tell it who is
    /// ahead.
    seed: bool,
    doubts: VecDeque<Instant>,
    outages: VecDeque<Instant>,
    faults: [u32; 6],
    /// Out of the order until then, after too many faults, and for how long
    /// next time.
    out_until: Option<Instant>,
    rest: Duration,
    /// Since when the order decides, and when what runs was last reported.
    on_since: Instant,
    reported: Instant,
    /// The cluster's order is still to be ended by this last replica.
    pub(super) to_end: bool,
    next_copy: Instant,
    copies: usize,
    last_copied: Option<PoolKey>,
}

impl OrderCtl {
    pub(super) fn new(config: &SharedSlotsConfig) -> Self {
        let now = Instant::now();
        OrderCtl {
            wanted: config.shared_order,
            fleet: false,
            on: false,
            epoch: 0,
            jumps: 0,
            line: 0,
            muted_until: None,
            open: HashMap::new(),
            last_call: None,
            to_send: Vec::new(),
            listening: false,
            polling: false,
            poll_again: false,
            more: 0,
            next_poll: None,
            next_look: now,
            new_limits: false,
            deferred: Vec::new(),
            seed: false,
            doubts: VecDeque::new(),
            outages: VecDeque::new(),
            faults: [0; 6],
            out_until: None,
            rest: config.order_rest,
            on_since: now,
            reported: now,
            to_end: false,
            next_copy: now,
            copies: 0,
            last_copied: None,
        }
    }

    /// Nothing more is asked of the cluster's order, and what it still
    /// answers is not heard.
    fn stop(&mut self) {
        self.on = false;
        self.epoch += 1;
        self.polling = false;
        self.poll_again = false;
        self.more = 0;
        self.next_poll = None;
        self.muted_until = None;
        self.to_send.clear();
    }

    pub(super) fn idle(&self) -> bool {
        self.open.is_empty()
    }

    /// Nothing that would still count is under way.
    pub(super) fn is_answered(&self) -> bool {
        !self.on || self.open.values().all(|call| call.epoch != self.epoch)
    }
}

fn in_range(ms: &std::ops::Range<u64>) -> Duration {
    Duration::from_millis(ms.start + rand::random::<u64>() % (ms.end - ms.start))
}

impl Scheduler {
    /// Whether the cluster's order decides who goes next here.
    pub(super) fn ordered(&self) -> bool {
        self.mode == SlotMode::Shared && self.shared.as_ref().is_some_and(|s| s.order.on)
    }

    /// Whether it should.
    pub(super) fn order_wanted(&self) -> bool {
        let takes_part = |o: &OrderCtl| o.wanted && o.fleet && o.out_until.is_none();
        self.replicas > 1 && self.shared.as_ref().is_some_and(|s| takes_part(&s.order))
    }

    /// Whether this replica, now alone, has the cluster's order to end.
    pub(super) fn order_to_end(&self) -> bool {
        self.replicas <= 1 && self.shared.as_ref().is_some_and(|s| s.order.to_end)
    }

    /// Whether a slot that is given back now goes back to the order.
    pub(super) fn releases_to_order(&self) -> bool {
        self.ordered()
            || self
                .shared
                .as_ref()
                .is_some_and(|s| s.reconciling.is_some_and(|r| r.quiesced && r.order))
    }

    pub(super) fn set_fleet(&mut self, replicas: usize, ordered: bool) {
        if let Some(s) = self.shared.as_mut() {
            s.order.fleet = ordered;
        }
        self.handle(Ctl::SetReplicas(replicas));
        self.follow_fleet();
    }

    /// Into the order, or out of it, if that is what should be.
    fn follow_fleet(&mut self) {
        let wanted = self.order_wanted();
        let on = self.shared.as_ref().is_some_and(|s| s.order.on);
        if on && !wanted {
            self.stop_order();
        }
        let synced = self.mode == SlotMode::Shared;
        let Some(s) = self.shared.as_mut().filter(|_| synced && on != wanted) else {
            return;
        };
        if s.reconciling.is_none_or(|r| r.order != wanted) {
            s.want_reconcile = true;
        }
        self.maybe_start_reconcile();
        self.dispatch_all();
        self.publish_stats();
    }

    // ---- calls ----------------------------------------------------------------

    fn call_order(&mut self, call: OrderCall, asked: Asked) -> u64 {
        let id = self.next_op_id;
        self.next_op_id += 1;
        let algorithm = self.algorithm;
        let Some(s) = self.shared.as_mut() else {
            return id;
        };
        let (epoch, sent) = (s.order.epoch, Instant::now());
        s.order.open.insert(id, Open { epoch, sent, asked });
        s.order.last_call = Some(sent);
        let fut = s.backend.order(OrderBy { algorithm, epoch }, call);
        let (tx, timeout) = (self.ctl_tx.clone(), s.config.op_timeout);
        tokio::spawn(async move {
            let result = answered(timeout, fut).await;
            let _ = tx.send(Ctl::OrderDone { id, result });
        });
        id
    }

    pub(super) fn order_done(&mut self, id: u64, result: Result<OrderAnswer, OrderError>) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let timeout = s.config.op_timeout;
        let Some(call) = s.order.open.remove(&id) else {
            return;
        };
        if call.epoch != s.order.epoch {
            // This may be what a reconcile waited for.
            self.maybe_start_reconcile();
            self.dispatch_all();
            return;
        }
        // A timer does not tell: an answer that was there all along while
        // this process stood still is as old as one that took its time, and
        // the slots it gives may be somebody else's by now.
        let result = if call.sent.elapsed() > timeout {
            Err(OrderError::Backend(format!(
                "the answer of the shared order is older than {timeout:?}"
            )))
        } else {
            result
        };
        let kind = call.asked.kind();
        if result.is_ok() {
            s.order.faults[kind] = 0;
        }
        match (call.asked, result) {
            (Asked::Report, result) => self.reported(kind, result),
            (asked, Ok(Ok(reply))) => self.replied(id, asked, reply),
            (_, Ok(Err(OrderRefusal::StartOver))) => {
                // It has forgotten this replica, and so everything.
                self.start_over(
                    "the shared order does not know this gateway's epoch",
                    true,
                    true,
                );
            }
            (_, Ok(Err(OrderRefusal::NotLive))) => {
                self.shared_failed("this gateway is not registered as live in the shared backend");
            }
            (_, Ok(Err(OrderRefusal::OldGateway))) => self.fleet_without_order(),
            (_, Err(e)) => self.order_failed(kind, &e),
        }
        self.maybe_start_reconcile();
        self.dispatch_all();
        self.publish_stats();
    }

    /// A call failed or was not answered.
    fn order_failed(&mut self, kind: usize, error: &OrderError) {
        let mut doubt = true;
        if let OrderError::Script(e) = error {
            let Some(s) = self.shared.as_mut() else {
                return;
            };
            s.order.faults[kind] += 1;
            if s.order.faults[kind] >= MAX_FAULTS {
                self.leave_order(e);
                return;
            }
            // The backend works: these have a count of their own.
            doubt = false;
        }
        if self
            .shared
            .as_ref()
            .is_some_and(|s| s.reconciling.is_some_and(|r| r.order))
        {
            // Starting over is what failed.
            self.order_down(&error.to_string());
        } else {
            self.start_over(&error.to_string(), false, doubt);
        }
    }

    /// Whether the last calls were applied is not known: report what runs
    /// here and send everyone waiting again. `doubt`: the backend itself may
    /// be out of order, as it is taken to be when that repeats.
    fn start_over(&mut self, reason: &str, seed: bool, doubt: bool) {
        let now = Instant::now();
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        self.stats.order.restarts.fetch_add(1, Ordering::Relaxed);
        s.order.seed |= seed;
        if doubt {
            s.order.doubts.push_back(now);
        }
        since(&mut s.order.doubts, now, DOUBTS_WITHIN);
        if doubt && s.order.doubts.len() > MAX_DOUBTS {
            self.order_down(reason);
            return;
        }
        tracing::debug!(reason, "starting over with the shared fairshare order");
        // From here on no answer to an earlier call counts, nor to a report.
        s.order.epoch += 1;
        s.reconciling = s.reconciling.filter(|r| !r.order);
        s.order.polling = false;
        s.order.poll_again = false;
        s.want_reconcile = true;
    }

    /// Redis had forgotten this replica. While nothing starts or ends here, no
    /// call finds that out.
    pub(super) fn report_again(&mut self) {
        if !self.ordered() {
            return;
        }
        self.start_over("the shared backend had forgotten this gateway", true, false);
        self.maybe_start_reconcile();
        self.dispatch_all();
        self.publish_stats();
    }

    /// The backend does not answer the order. Limits are enforced per replica
    /// until it does; but an order that comes back and goes down again and
    /// again asks more than the backend can do, which claims may not.
    fn order_down(&mut self, reason: &str) {
        let now = Instant::now();
        if let Some(s) = self.shared.as_mut().filter(|s| s.order.on) {
            s.order.outages.push_back(now);
            since(&mut s.order.outages, now, OUTAGES_WITHIN);
            if s.order.outages.len() >= MAX_OUTAGES {
                s.order.outages.clear();
                s.order.doubts.clear();
                self.leave_order(reason);
                return;
            }
        }
        self.shared_failed(reason);
    }

    /// Calls fail in the order itself, again and again: this replica goes on
    /// without it for a while. Its heartbeat then says so, and the others
    /// follow.
    fn leave_order(&mut self, error: &str) {
        let now = Instant::now();
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let first = s.config.order_rest;
        if s.order.on && now - s.order.on_since > first * 10 {
            s.order.rest = first;
        }
        let rest = s.order.rest;
        s.order.rest = (rest * 2).min(first * MAX_REST);
        s.order.out_until = Some(now + rest);
        s.order.faults = [0; 6];
        self.stats.order.left.fetch_add(1, Ordering::Relaxed);
        self.stats.order.takes_part.store(false, Ordering::Relaxed);
        self.stats.order.changed.notify_one();
        tracing::error!(
            error,
            again_in_secs = rest.as_secs(),
            "the shared fairshare order keeps failing; this gateway leaves it and decides who \
             goes next among its own requests"
        );
        self.back_to_claims();
    }

    /// A replica without the order is live.
    fn fleet_without_order(&mut self) {
        if let Some(s) = self.shared.as_mut() {
            s.order.fleet = false;
            s.order.to_end = false;
        }
        self.back_to_claims();
    }

    /// Go on with claims, after a reconcile of their kind.
    fn back_to_claims(&mut self) {
        self.stop_order();
        if let Some(s) = self.shared.as_mut() {
            s.want_reconcile = true;
        }
    }

    // ---- reports --------------------------------------------------------------

    /// Report what runs here to the order, instead of a reconcile. Alone,
    /// this ends the order.
    pub(super) fn report(&mut self) {
        self.give_up_holds();
        let multi = self.replicas > 1;
        let mut holdings: HashMap<String, PoolHoldings> = HashMap::new();
        for pool in self.pools.values() {
            if let Some(mut h) = pool.holdings() {
                for (here, there) in pool.given_to_others() {
                    count(&mut h.tenants, here, -1);
                    count(&mut h.tenants, there, 1);
                }
                holdings.insert(h.pool.clone(), h);
            }
        }
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        // Not counted above any more, so there is nothing left to release.
        s.deferred.clear();
        for (key, ended) in &s.order.deferred {
            let h = holdings.entry(key.slot_id()).or_default();
            h.pool = key.slot_id();
            h.in_flight += 1;
            h.slots += ended.run.slots;
            count(&mut h.tenants, tenant_there(&ended.run), 1);
            count(&mut h.keys, ended.run.key, 1);
        }
        s.want_reconcile = false;
        s.reconciling = Some(Reconciling {
            quiesced: multi && !s.failing,
            unrecorded_at: s.unrecorded,
            order: true,
        });
        // By the clock, so that it rises over a restart too.
        let ahead = match s.order.jumps {
            0 => 0,
            n => 1_000 * 8u64.pow(n),
        };
        let by_clock = unix_ms() + ahead;
        s.order.epoch = by_clock.max(s.order.epoch + 1).min(MAX_EPOCH);
        // An answer to a poll from before no longer counts, so do not wait
        // for it with the next one.
        s.order.polling = false;
        s.order.poll_again = false;
        let call = OrderCall::Reconcile {
            holdings: holdings.into_values().collect(),
            sole: !multi,
        };
        self.call_order(call, Asked::Report);
    }

    fn reported(&mut self, kind: usize, answer: Result<OrderAnswer, OrderError>) {
        let multi = self.replicas > 1;
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let reply = match answer {
            Ok(Ok(reply)) => reply,
            Ok(Err(OrderRefusal::StartOver)) => {
                // An earlier run of this gateway had a clock ahead of ours.
                s.reconciling = None;
                s.want_reconcile = true;
                s.order.jumps += 1;
                if s.order.jumps > MAX_JUMPS {
                    s.order.jumps = 0;
                    self.shared_failed("the shared order knows a higher epoch of this gateway");
                }
                return;
            }
            Ok(Err(OrderRefusal::NotLive)) => {
                s.reconciling = None;
                return self
                    .shared_failed("this gateway is not registered as live in the shared backend");
            }
            Ok(Err(OrderRefusal::OldGateway)) => {
                s.reconciling = None;
                return self.fleet_without_order();
            }
            Err(e) => {
                self.order_failed(kind, &e);
                return;
            }
        };
        let Some(run) = s.reconciling.take() else {
            return;
        };
        let now = Instant::now();
        s.order.jumps = 0;
        s.next_reconcile = now + s.config.reconcile_interval;
        if s.failing {
            s.failing = false;
            tracing::info!("shared fairshare slots reachable again; holdings reconciled");
        }
        if !multi {
            s.order.to_end = reply.line != 0;
            return;
        }
        if !run.quiesced && run.unrecorded_at != s.unrecorded {
            // Local admissions moved on while it ran; now that the backend
            // answers, a quiesced one settles it.
            s.want_reconcile = true;
            return;
        }
        s.synced = true;
        let entering = !s.order.on;
        if entering {
            s.order.on_since = now;
            tracing::info!("the shared fairshare order decides who goes next");
        }
        let seed = entering || std::mem::take(&mut s.order.seed);
        s.order.on = true;
        s.order.to_end = true;
        s.order.reported = now;
        s.order.line = reply.line;
        s.order.muted_until = after(now, reply.mute_ms);
        s.order.next_poll = None;
        s.order.more = 0;
        let deferred = std::mem::take(&mut s.order.deferred);
        let slots = std::mem::take(&mut s.deferred);
        self.apply_mode();
        self.unblock_all();
        for slot in slots {
            self.spawn_release(slot);
        }
        for (key, ended) in deferred {
            self.send_release(&key, ended);
        }
        let ceiling = self.capacity.max_in_flight();
        let mut seeds = Vec::new();
        let mut to_send = Vec::new();
        for (key, pool) in self.pools.iter_mut() {
            pool.enlist_all(&mut self.next_op_id);
            if pool.to_send() {
                to_send.push(key.clone());
            }
            let standings = seed.then(|| pool.standings());
            if let Some(standings) = standings.filter(|s| !s.tenants.is_empty()) {
                pool.line.seeding = true;
                seeds.push((key.clone(), pool.order_config(ceiling), standings));
            }
        }
        to_send.sort_unstable_by_key(PoolKey::slot_id);
        if let Some(s) = self.shared.as_mut() {
            s.order.to_send = to_send;
        }
        for (key, config, seed) in seeds {
            let call = OrderCall::Seed {
                pool: key.slot_id(),
                config,
                seed,
            };
            self.call_order(call, Asked::Seed { pool: key });
        }
        self.take_counts(&reply);
        self.take_grants(&reply, &[]);
        self.poll_if_more(&reply);
    }

    /// The order no longer decides here. Everyone waiting is in this
    /// replica's queues only, which go on from what the cluster knew.
    pub(super) fn stop_order(&mut self) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let was_on = s.order.on;
        s.order.stop();
        if s.reconciling.is_some_and(|r| r.order) {
            s.reconciling = None;
        }
        for _ in s.order.deferred.drain(..) {
            s.unrecorded = s.unrecorded.wrapping_add(1);
        }
        if !was_on {
            return;
        }
        // The next heartbeat finds out what comes next: all that keeps this
        // replica out may be that Redis forgot it.
        self.stats.order.changed.notify_one();
        tracing::info!("the shared fairshare order no longer decides who goes next here");
        for pool in self.pools.values_mut() {
            pool.adopt_copy();
            pool.leave_line();
        }
    }

    /// Slots held here for sessions' next steps: the order holds them itself.
    fn give_up_holds(&mut self) {
        let mut given_up = Vec::new();
        for (key, pool) in self.pools.iter_mut().filter(|(_, p)| p.affinity.held() > 0) {
            for hold in pool.affinity.give_up() {
                given_up.push((key.clone(), hold));
            }
        }
        for (key, hold) in given_up {
            self.release_slot(&key, hold.tenant, hold.key, 1);
        }
    }

    // ---- answers --------------------------------------------------------------

    fn replied(&mut self, id: u64, asked: Asked, reply: OrderReply) {
        let mut arrived = Vec::new();
        match asked {
            Asked::Arrive { pool, ids } => {
                if let Some(pool) = self.pools.get_mut(&pool) {
                    pool.line.calls = pool.line.calls.saturating_sub(1);
                    pool.lined_up(&ids, reply.line);
                }
                arrived = ids;
            }
            Asked::Release { pool } => {
                if let Some(pool) = self.pools.get_mut(&pool) {
                    pool.note_settled(id, reply.now);
                }
            }
            Asked::Seed { pool } => {
                if let Some(pool) = self.pools.get_mut(&pool) {
                    pool.line.seeding = false;
                }
            }
            Asked::Leave | Asked::Report => {}
            Asked::Poll => {
                if let Some(s) = self.shared.as_mut() {
                    s.order.polling = false;
                }
            }
        }
        if let Some(s) = self.shared.as_mut() {
            // Answers may overtake each other; lines are numbered upwards.
            let new = reply.line > s.order.line;
            if new {
                s.order.line = reply.line;
                s.order.muted_until = after(Instant::now(), reply.mute_ms);
            }
            // The requests of this call may have joined a line that has
            // ended since.
            let line = s.order.line;
            if new || (reply.line != line && !arrived.is_empty()) {
                self.line_is(line);
            }
        }
        self.take_counts(&reply);
        self.take_grants(&reply, &arrived);
        self.poll_if_more(&reply);
        let again = |o: &OrderCtl| o.poll_again && !o.polling;
        if self.shared.as_ref().is_some_and(|s| again(&s.order)) {
            self.poll_now();
        }
    }

    fn take_counts(&mut self, reply: &OrderReply) {
        if let Some(s) = self.shared.as_mut() {
            s.cluster_in_flight = Some(reply.global);
        }
        for counts in &reply.pools {
            let Some(key) = PoolKey::from_slot_id(&counts.pool) else {
                continue;
            };
            if let Some(pool) = self.pools.get_mut(&key) {
                pool.cluster_in_flight = Some(counts.slots);
                self.publish_model_load(&key);
            }
        }
    }

    fn take_grants(&mut self, reply: &OrderReply, arrived: &[u64]) {
        for grant in &reply.grants {
            let key = PoolKey::from_slot_id(&grant.pool).unwrap_or(PoolKey::Unrouted);
            let pool = self.pools.get_mut(&key);
            let arriving = arrived.contains(&grant.id);
            let before = pool.as_ref().map_or(0, |p| p.queued_total);
            let served = pool.is_some_and(|p| p.serve_given(grant, reply.now, arriving));
            let after = self.pools.get(&key).map_or(0, |p| p.queued_total);
            self.queued_total = self.queued_total.saturating_sub(before - after);
            if served {
                self.in_flight += 1;
                self.publish_model_load(&key);
            } else {
                self.return_slot(&key, grant);
            }
            if self.pools.get(&key).is_some_and(Pool::to_send) {
                self.has_to_send(&key);
            }
        }
    }

    /// Nobody is there for a slot: give it back.
    fn return_slot(&mut self, key: &PoolKey, grant: &OrderGrant) {
        self.stats.order.returned.fetch_add(1, Ordering::Relaxed);
        let release = OrderRelease {
            pool: grant.pool.clone(),
            tenant: grant.tenant,
            key: grant.key,
            slots: grant.slots,
            charged: grant.charged.clone(),
            end: OrderEnd::Undo,
            hold: None,
        };
        let asked = Asked::Release { pool: key.clone() };
        self.call_order(OrderCall::Release(Box::new(release)), asked);
    }

    fn poll_if_more(&mut self, reply: &OrderReply) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if !reply.more {
            s.order.more = 0;
            return;
        }
        s.order.more = s.order.more.saturating_add(1);
        let pause = u64::from(s.order.more.saturating_sub(EAGER)).min(MAX_PAUSE_MS);
        let at = Instant::now() + Duration::from_millis(pause);
        if pause == 0 {
            self.poll_now();
        } else {
            s.order.next_poll = Some(at);
        }
    }

    // ---- releases -------------------------------------------------------------

    /// A request has ended here: give its slot back to the order, or let it
    /// keep the slot for its session.
    pub(super) fn finish(&mut self, key: &PoolKey, ended: Finished) {
        let run = &ended.run;
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(pool) = self.pools.get_mut(key) {
            pool.release(run.tenant, run.key, run.slots);
        }
        // One is running, or is about to when all calls are answered.
        let wait = self.quiescing();
        match self.shared.as_mut().filter(|_| wait) {
            Some(s) => s.order.deferred.push((key.clone(), ended)),
            None => self.send_release(key, ended),
        }
        if let Some(pool) = self.pools.get_mut(key) {
            pool.settle_idle();
        }
        self.publish_model_load(key);
    }

    fn send_release(&mut self, key: &PoolKey, ended: Finished) {
        let Finished {
            run,
            end,
            bill,
            hold,
        } = ended;
        let release = OrderRelease {
            pool: key.slot_id(),
            tenant: tenant_there(&run),
            key: run.key,
            slots: run.slots,
            // A bill of this replica's own ledger is none of the cluster's,
            // which then bills all of it.
            charged: run
                .given
                .as_ref()
                .map_or_else(|| run.charged.clone(), |given| given.charged.clone()),
            end,
            hold: hold.map(|(hold, arrived)| SlotHold {
                arrived_ago: arrived.elapsed(),
                ..hold
            }),
        };
        let asked = Asked::Release { pool: key.clone() };
        let id = self.call_order(OrderCall::Release(Box::new(release)), asked);
        // One put off by a report may be the last thing that happens here.
        if let Some(pool) = self.pools.get_mut(key).filter(|p| !p.is_idle()) {
            pool.note_ended(id, &run, bill);
        }
    }

    // ---- what is due ----------------------------------------------------------

    /// A new request waits in `key`'s pool.
    pub(super) fn enlist(&mut self, key: &PoolKey, of: Uuid) {
        let id = self.next_op_id;
        self.next_op_id += 1;
        if let Some(pool) = self.pools.get_mut(key) {
            pool.enlist(of, id);
        }
        self.has_to_send(key);
    }

    pub(super) fn has_to_send(&mut self, key: &PoolKey) {
        if let Some(s) = self.shared.as_mut() {
            if !s.order.to_send.contains(key) {
                s.order.to_send.push(key.clone());
            }
        }
    }

    fn line_is(&mut self, line: u64) {
        let mut out = Vec::new();
        for (key, pool) in self.pools.iter_mut() {
            pool.line_changed(line);
            if pool.to_send() {
                out.push(key.clone());
            }
        }
        for key in out {
            self.has_to_send(&key);
        }
    }

    /// Send what there is to send. Nothing during a report, which everyone
    /// follows.
    pub(super) fn dispatch_ordered(&mut self) {
        if self.quiescing() {
            return;
        }
        self.send_leaving();
        let now = Instant::now();
        let ceiling = self.capacity.max_in_flight();
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let at_once = s.config.max_pending_per_pool.max(1);
        if s.order.muted_until.is_some_and(|t| t <= now) {
            s.order.muted_until = None;
        }
        if self.queued_total > 0 && s.order.next_poll.is_none() {
            s.order.next_poll = Some(now + s.order.poll_pause());
        }
        if s.order.muted_until.is_none() {
            let mut pools = std::mem::take(&mut s.order.to_send);
            for key in &pools {
                while let Some(pool) = self.pools.get_mut(key) {
                    if pool.line.calls >= at_once || pool.line.seeding || !pool.to_send() {
                        break;
                    }
                    let waiters = pool.next_arrivals(ORDER_BATCH, now);
                    if waiters.is_empty() {
                        break;
                    }
                    pool.line.calls += 1;
                    let config = pool.order_config(ceiling);
                    pool.line.sent = Some(config.clone());
                    let asked = Asked::Arrive {
                        pool: key.clone(),
                        ids: waiters.iter().map(|w| w.id).collect(),
                    };
                    let call = OrderCall::Arrive {
                        pool: key.slot_id(),
                        config,
                        waiters,
                    };
                    self.call_order(call, asked);
                }
            }
            pools.retain(|key| self.pools.get(key).is_some_and(Pool::to_send));
            if let Some(s) = self.shared.as_mut() {
                s.order.to_send = pools;
            }
        }
        if self.shared.as_ref().is_some_and(|s| s.order.new_limits) {
            self.poll_now();
        }
    }

    fn send_leaving(&mut self) {
        let leaving = |p: &mut Pool| std::mem::take(&mut p.line.leaving);
        let ids: Vec<u64> = self.pools.values_mut().flat_map(leaving).collect();
        for ids in ids.chunks(ORDER_BATCH) {
            self.call_order(OrderCall::Leave(ids.to_vec()), Asked::Leave);
        }
    }

    pub(super) fn poked(&mut self) {
        if self.ordered() && !self.quiescing() {
            self.poll_now();
        }
    }

    /// Limits may have changed.
    pub(super) fn new_limits(&mut self) {
        if let Some(s) = self.shared.as_mut().filter(|s| s.order.on) {
            s.order.new_limits = true;
        }
    }

    /// Ask for offers, with one call at a time.
    fn poll_now(&mut self) {
        // The report collects them.
        if self.quiescing() {
            return;
        }
        let ceiling = self.capacity.max_in_flight();
        let now = Instant::now();
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if s.order.polling {
            s.order.poll_again = true;
            return;
        }
        s.order.polling = true;
        s.order.poll_again = false;
        s.order.new_limits = false;
        s.order.next_poll = (self.queued_total > 0).then(|| now + s.order.poll_pause());
        let mut configs = Vec::new();
        let mut starving = Vec::new();
        for (key, pool) in self.pools.iter_mut().filter(|(_, p)| p.queued_total > 0) {
            let config = pool.order_config(ceiling);
            if pool.line.sent.as_ref().is_some_and(|sent| *sent != config) {
                pool.line.sent = Some(config.clone());
                configs.push((key.slot_id(), config));
            }
            if pool.affinity.holds_on()
                && pool
                    .oldest_eligible()
                    .is_some_and(|t| pool.affinity.aged(t, now))
            {
                starving.push(key.slot_id());
            }
        }
        let call = OrderCall::Poll {
            configs,
            starving,
            starving_for: STARVING_FOR,
        };
        self.call_order(call, Asked::Poll);
    }

    /// When the order next needs attention.
    pub(super) fn order_deadline(&self) -> Option<Instant> {
        let s = self.shared.as_ref()?;
        let back = s.order.out_until;
        if !self.ordered() || self.quiescing() {
            return back;
        }
        let poll = s.order.next_poll.filter(|_| !s.order.polling);
        let look = (self.queued_total > 0).then_some(s.order.next_look);
        let copy = (self.in_flight + self.queued_total > 0 && s.order.copies == 0)
            .then_some(s.order.next_copy);
        [back, poll, look, copy, s.order.muted_until]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn order_timer(&mut self, now: Instant) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if s.order.out_until.is_some_and(|t| t <= now) {
            s.order.out_until = None;
            self.stats.order.takes_part.store(true, Ordering::Relaxed);
            self.stats.order.changed.notify_one();
            tracing::info!("this gateway takes part in the shared fairshare order again");
            self.follow_fleet();
        }
        if !self.ordered() || self.quiescing() {
            return;
        }
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let poll = !s.order.polling && s.order.next_poll.is_some_and(|t| t <= now);
        let copy = s.order.copies == 0 && s.order.next_copy <= now;
        if self.queued_total > 0 && s.order.next_look <= now {
            s.order.next_look = now + in_range(&POLL_MS);
            self.look_after_waiting();
        }
        if poll {
            self.poll_unless_done(now);
        }
        if copy {
            self.copy_standings(now);
        }
    }

    /// The regular look at those who wait: drop who has gone, and send who
    /// is not in line yet.
    fn look_after_waiting(&mut self) {
        let mut gone = Vec::new();
        let mut unsent = Vec::new();
        for (key, pool) in self.pools.iter_mut().filter(|(_, p)| p.queued_total > 0) {
            let n = pool.prune_dead_waiters();
            if n > 0 {
                self.queued_total = self.queued_total.saturating_sub(n);
                pool.settle_idle();
                gone.push(key.clone());
            }
            pool.hurry_all();
            if pool.to_send() {
                unsent.push(key.clone());
            }
        }
        for key in gone {
            self.publish_model_load(&key);
        }
        for key in unsent {
            self.has_to_send(&key);
        }
    }

    /// The regular poll, for offers nobody told of, unless a call has just
    /// asked for them.
    fn poll_unless_done(&mut self, now: Instant) {
        let ceiling = self.capacity.max_in_flight();
        let news = self.pools.values().any(|p| {
            let sent = p.line.sent.as_ref();
            p.queued_total > 0
                && (p.affinity.holds_on() || sent.is_some_and(|c| *c != p.order_config(ceiling)))
        });
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if self.queued_total == 0 && s.order.more == 0 {
            s.order.next_poll = None;
            return;
        }
        let just_called = s
            .order
            .last_call
            .is_some_and(|t| now.saturating_duration_since(t) < JUST_CALLED);
        if just_called && s.order.more == 0 && s.order.listening && !news {
            s.order.next_poll = Some(now + s.order.poll_pause());
        } else {
            self.poll_now();
        }
    }

    // ---- standings ------------------------------------------------------------

    /// Read how things stand in the cluster in the pools used here.
    fn copy_standings(&mut self, now: Instant) {
        let mut keys: Vec<&PoolKey> = self
            .pools
            .iter()
            .filter(|(_, p)| !p.is_idle())
            .map(|(key, _)| key)
            .collect();
        keys.sort_unstable_by_key(|key| key.slot_id());
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        s.order.next_copy = now + COPY_EVERY;
        // Some at a time, going on after the last one.
        let last = s.order.last_copied.as_ref().map(PoolKey::slot_id);
        let start = last.map_or(0, |last| keys.partition_point(|key| key.slot_id() <= last));
        let some = keys[start..].iter().chain(&keys[..start]).take(COPIES);
        let some: Vec<PoolKey> = some.map(|key| (*key).clone()).collect();
        s.order.last_copied = some.last().cloned();
        s.order.copies = some.len();
        for pool in some {
            let (tenants, keys) = self.pools[&pool].members();
            let (id, algorithm) = (pool.slot_id(), self.algorithm);
            let fut = s.backend.order_usage(algorithm, id, tenants, keys);
            let (tx, timeout) = (self.ctl_tx.clone(), s.config.op_timeout);
            tokio::spawn(async move {
                let usage = answered(timeout, fut).await.map(Box::new);
                let _ = tx.send(Ctl::StandingsRead { pool, usage });
            });
        }
    }

    pub(super) fn standings_read(
        &mut self,
        pool: &PoolKey,
        usage: Result<Box<OrderUsage>, OrderError>,
    ) {
        let on = self.ordered();
        if let Some(s) = self.shared.as_mut() {
            s.order.copies = s.order.copies.saturating_sub(1);
        }
        // One that failed is read again in a while: calls that matter find
        // out about an outage themselves.
        if let (Ok(usage), Some(pool), true) = (usage, self.pools.get_mut(pool), on) {
            if !pool.is_idle() {
                pool.set_copy(*usage);
            }
        }
    }

    /// Whether the regular report is to wait, for as long as somebody waits.
    pub(super) fn put_off_report(&self, now: Instant) -> bool {
        let Some(s) = self.shared.as_ref().filter(|s| s.order.on) else {
            return false;
        };
        let every = if self.queued_total > 0 {
            REPORT_AT_LAST
        } else {
            REPORT_EVERY
        };
        now - s.order.reported < s.config.reconcile_interval * every
    }
}

impl OrderCtl {
    fn poll_pause(&self) -> Duration {
        in_range(if self.listening {
            &POLL_MS
        } else {
            &POLL_UNHEARD_MS
        })
    }

    pub(super) fn listens(&mut self, listening: bool) {
        self.listening = listening;
        // The pause it chose may be the longer one.
        if self.next_poll.is_some() {
            self.next_poll = Some(Instant::now() + self.poll_pause());
        }
    }
}

#[cfg(test)]
impl Scheduler {
    /// What should not be there when nothing waits or runs any more.
    pub(super) fn leftovers(&self) -> Vec<String> {
        let mut left: Vec<String> = self.pools.values().flat_map(Pool::leftovers).collect();
        if let Some(s) = &self.shared {
            let o = &s.order;
            for (what, n) in [
                ("calls not answered", o.open.len()),
                ("pools to send", o.to_send.len()),
                ("releases put off", o.deferred.len() + s.deferred.len()),
                ("claims under way", s.ops),
                ("copies", o.copies),
                ("reports", usize::from(s.reconciling.is_some())),
            ] {
                if n > 0 {
                    left.push(format!("{n} {what}"));
                }
            }
        }
        let [queued, running] = [self.queued_total, self.in_flight];
        if queued + running > 0 {
            left.push(format!("{queued} queued and {running} running in all"));
        }
        left
    }
}

/// Keep the times within `time` before `now`.
fn since(times: &mut VecDeque<Instant>, now: Instant, time: Duration) {
    while times.front().is_some_and(|t| now - *t > time) {
        times.pop_front();
    }
}

/// The tenant a request's slot counts for in the cluster.
fn tenant_there(run: &Run) -> Uuid {
    run.given.as_ref().map_or(run.tenant, |given| given.tenant)
}

fn count(list: &mut Vec<(Uuid, usize)>, id: Uuid, by: isize) {
    match list.iter_mut().find(|(known, _)| *known == id) {
        Some((_, n)) => *n = n.saturating_add_signed(by),
        None => list.push((id, by.max(0) as usize)),
    }
    list.retain(|(_, n)| *n > 0);
}

fn after(now: Instant, ms: u64) -> Option<Instant> {
    (ms > 0).then(|| now + Duration::from_millis(ms))
}

async fn answered<T>(timeout: Duration, fut: OrderFuture<T>) -> Result<T, OrderError> {
    match tokio::time::timeout(timeout, fut).await {
        Ok(result) => result,
        Err(_) => Err(OrderError::Backend(format!(
            "the shared order did not answer within {timeout:?}"
        ))),
    }
}
