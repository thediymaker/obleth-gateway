//! Shared mode with one order for the whole cluster ([`crate::cluster`]):
//! this replica sends its waiting requests there and starts those it is
//! given a slot for, instead of choosing among its own and asking for one.
//!
//! The scheduler never waits for an answer. It goes on with what it knows
//! and sends, and an answer comes back as a [`Ctl::OrderDone`].
//!
//! # Few calls that say much
//! The backend runs one call at a time, so what a call costs is what all
//! replicas wait for. A few are under way at once at most
//! ([`SharedSlotsConfig::order_calls`]). What ends or arrives meanwhile, and
//! every poke, gathers and goes together with the next one, which leaves as
//! soon as one of them is answered; nothing waits while nothing is under way.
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
//! # When it is too much
//! The order costs the backend more than claims do. When slots stand empty
//! because calls queue (see [`strain`](super::strain)), this replica leaves
//! the order, says so with its next heartbeat, and the others follow with
//! their next call. It comes back once requests end here half as often as
//! then, and tries in any case after some time, in case it was the backend
//! that was slow: later each time that repeats.
//!
//! # In and out
//! The replica takes part while more than one replica is live and all of
//! them do ([`FairShare::set_fleet`]). Into and out of it leads a report of
//! what runs here, during which nothing is admitted, as into shared mode.

use super::strain::Strain;
use super::*;
use crate::cluster::{
    OrderArrivals, OrderCounts, OrderExchange, OrderGrant, OrderRefusal, OrderRelease, OrderReply,
};
use crate::pool::{ClusterQueue, Run};
use crate::shared::{in_parts, OrderBy, OrderCall, OrderError};

/// While something waits here, offers are asked for this often, in ms, when
/// no poke came: at a time picked from the range, so that replicas do not
/// ask together. The second range is for a replica that hears no pokes.
const POLL_MS: std::ops::Range<u64> = 100..150;
const POLL_UNHEARD_MS: std::ops::Range<u64> = 20..40;
/// A call sent so recently has collected the offers too.
const JUST_CALLED: Duration = Duration::from_millis(75);
/// Slots given back in one call, and those with what else it says: a call
/// full of them, that gives as many again, takes about 3 ms.
const ENDS_PER_CALL: usize = 6;
const SAID_PER_CALL: usize = 12;
/// After this long a call no longer keeps others from being sent.
const PATIENCE: Duration = Duration::from_millis(30);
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
/// Out because it was more than the backend could do, a replica looks sooner
/// by this factor whether that has changed: whether requests end this much
/// less often here. After as many such looks it comes back whatever they say.
const OVERLOAD_REST: u32 = 6;
const LESS: f64 = 0.5;
/// How often the cluster's standings are read, to go on from without it, when
/// up to so many tenants and keys are here. With more it is that much longer,
/// up to ten times: each of them takes Redis more than 10 us, on every replica.
const COPY_EVERY: Duration = Duration::from_secs(1);
const COPY_IDS: usize = 250;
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
    /// Requests that arrived, by pool, and numbers of bills that were told.
    /// With neither it asked for what is on offer, or some left the line.
    Turn {
        kinds: Kinds,
        arrived: Vec<(PoolKey, Vec<u64>)>,
        ended: Vec<Ended>,
    },
    Report,
    Seed {
        pool: PoolKey,
    },
}

/// What a call has in it, a bit each: the counts of failures it goes into.
type Kinds = u8;
const ARRIVE: Kinds = 1;
const RELEASE: Kinds = 2;
const LEAVE: Kinds = 4;
const POLL: Kinds = 8;
const REPORT: Kinds = 16;
const SEED: Kinds = 32;

impl Asked {
    fn kind(&self) -> OrderKind {
        match self {
            Asked::Turn { kinds: POLL, .. } => OrderKind::Poll,
            Asked::Turn { .. } => OrderKind::Turn,
            Asked::Report => OrderKind::Report,
            Asked::Seed { .. } => OrderKind::Seed,
        }
    }

    fn kinds(&self) -> Kinds {
        match self {
            Asked::Turn { kinds, .. } => *kinds,
            Asked::Report => REPORT,
            Asked::Seed { .. } => SEED,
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

/// A request whose slot is given back.
#[derive(Debug, Clone)]
struct Ended {
    key: PoolKey,
    /// The number its bill is noted under ([`Pool::note_ended`]).
    id: u64,
    /// When it ended.
    at: Instant,
    /// How long it held its slots, in ms; 0 if nothing ran.
    ran: f64,
    slots: usize,
}

/// A slot to be given back with one of the next calls.
struct Ending {
    of: Ended,
    release: OrderRelease,
    /// When the step arrived whose slot is to be held.
    arrived: Option<Instant>,
}

/// Out of the order because it was more than the backend could do.
struct Overload {
    /// How many requests ended here in a second then.
    rate: f64,
    /// When that was last looked at, and how many had ended by then.
    looked: Instant,
    ended: u64,
    /// When to try again, however many there are.
    at_latest: Instant,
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
    /// Something is on offer here, of this number; `u64::MAX` when that is not
    /// known.
    poked: Option<u64>,
    /// The latest offer an answer to this epoch knew of: all of this gateway
    /// up to it have been collected.
    collected: u64,
    /// A call is due, to ask for offers if there is nothing else to say.
    poll: bool,
    /// Answers in a row that something is left to do.
    more: u32,
    next_poll: Option<Instant>,
    /// When to look for those who gave up waiting, and for those not sent
    /// yet. By a clock of its own: every poke puts the next poll off.
    next_look: Instant,
    /// Limits changed: tell the cluster with the next poll, now.
    new_limits: bool,
    /// Slots to give back. A report still counts them, and they wait for it.
    ended: VecDeque<Ending>,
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
    /// Whether it is more than the backend can do, why this replica is out if
    /// it was, and for how long that takes it out next time.
    strain: Strain,
    overload: Option<Overload>,
    overload_rest: Duration,
    /// Requests that ended here, in the order or not.
    ran: u64,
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
            poked: None,
            collected: 0,
            poll: false,
            more: 0,
            next_poll: None,
            next_look: now,
            new_limits: false,
            ended: VecDeque::new(),
            seed: false,
            doubts: VecDeque::new(),
            outages: VecDeque::new(),
            faults: [0; 6],
            out_until: None,
            rest: config.order_rest,
            strain: Strain::new(now),
            overload: None,
            overload_rest: config.order_rest / OVERLOAD_REST,
            ran: 0,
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
        self.poked = None;
        self.poll = false;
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

    fn call_order(&mut self, call: OrderCall, asked: Asked) {
        let id = self.next_op_id;
        self.next_op_id += 1;
        let algorithm = self.algorithm;
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        self.stats.order.called(asked.kind());
        let (epoch, sent) = (s.order.epoch, Instant::now());
        s.order.open.insert(id, Open { epoch, sent, asked });
        s.order.last_call = Some(sent);
        let fut = s.backend.order(OrderBy { algorithm, epoch }, call);
        let (tx, timeout) = (self.ctl_tx.clone(), s.config.op_timeout);
        tokio::spawn(async move {
            let result = answered(timeout, fut).await;
            let _ = tx.send(Ctl::OrderDone { id, result });
        });
    }

    pub(super) fn order_done(&mut self, id: u64, result: Result<OrderAnswer, OrderError>) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let timeout = s.config.op_timeout;
        let Some(call) = s.order.open.remove(&id) else {
            return;
        };
        if let Ok(Ok(reply)) = &result {
            let stats = &self.stats.order;
            stats.answered(call.asked.kind(), &reply.tally, reply.script_us);
        }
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
        let kinds = call.asked.kinds();
        if result.is_ok() {
            s.order.strain.answered(call.sent.elapsed());
            for faults in s.order.faults_of(kinds) {
                *faults = 0;
            }
        }
        match (call.asked, result) {
            (Asked::Report, result) => self.reported(kinds, result),
            (asked, Ok(Ok(reply))) => self.replied(asked, reply),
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
            (_, Err(e)) => self.order_failed(kinds, &e),
        }
        self.maybe_start_reconcile();
        self.dispatch_all();
        self.publish_stats();
    }

    /// A call failed or was not answered.
    fn order_failed(&mut self, kinds: Kinds, error: &OrderError) {
        let mut doubt = true;
        if let OrderError::Script(e) = error {
            let Some(s) = self.shared.as_mut() else {
                return;
            };
            let mut most = 0;
            for faults in s.order.faults_of(kinds) {
                *faults += 1;
                most = most.max(*faults);
            }
            if most >= MAX_FAULTS {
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
        s.order.faults = [0; 6];
        self.stats.order.left.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            error,
            again_in_secs = rest.as_secs(),
            "the shared fairshare order keeps failing; this gateway leaves it and decides who \
             goes next among its own requests"
        );
        self.stay_out(rest, None);
    }

    /// Every call is answered, but slots wait for them for too long: claims
    /// cost the backend less. Its heartbeat says so at once, and all others
    /// follow with their next call.
    fn leave_overloaded(&mut self, now: Instant, rate: f64) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let first = s.config.order_rest / OVERLOAD_REST;
        if now - s.order.on_since > first * 10 {
            s.order.overload_rest = first;
        }
        let rest = s.order.overload_rest;
        s.order.overload_rest = (rest * 2).min(first * MAX_REST);
        let ended = s.order.ran;
        self.stats.order.overloaded.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            requests_per_sec = rate.round(),
            look_again_in_secs = rest.as_secs(),
            back_in_secs_at_most = rest.as_secs() * u64::from(OVERLOAD_REST),
            "requests are too short and too many for the shared fairshare order: slots stand \
             empty while the backend works it out; the gateways decide who goes next among \
             their own requests until there are fewer"
        );
        let looked = now;
        self.stay_out(
            rest,
            Some(Overload {
                rate,
                looked,
                ended,
                at_latest: now + rest * OVERLOAD_REST,
            }),
        );
    }

    /// Take no part for `rest`, or until what overloads the backend is less.
    fn stay_out(&mut self, rest: Duration, overload: Option<Overload>) {
        let why = match overload {
            Some(_) => PartState::Overloaded,
            None => PartState::Failing,
        };
        self.stats.order.part.store(why as u8, Ordering::Relaxed);
        if let Some(s) = self.shared.as_mut() {
            s.order.out_until = Some(Instant::now() + rest);
            s.order.overload = overload;
        }
        self.stats.order.takes_part.store(false, Ordering::Relaxed);
        self.stats.order.changed.notify_one();
        self.back_to_claims();
    }

    pub(super) fn count_ended(&mut self) {
        if let Some(s) = self.shared.as_mut() {
            s.order.ran += 1;
        }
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
                    add_to(&mut h.tenants, here, -1);
                    add_to(&mut h.tenants, there, 1);
                }
                holdings.insert(h.pool.clone(), h);
            }
        }
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        // Not counted above any more, so there is nothing left to release.
        s.deferred.clear();
        for Ending { release: r, .. } in &s.order.ended {
            let h = holdings.entry(r.pool.clone()).or_default();
            h.pool.clone_from(&r.pool);
            h.in_flight += 1;
            h.slots += r.slots;
            add_to(&mut h.tenants, r.tenant, 1);
            add_to(&mut h.keys, r.key, 1);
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
        // Nothing is on offer to a replica that reports.
        s.order.poked = None;
        s.order.poll = false;
        let call = OrderCall::Reconcile {
            holdings: holdings.into_values().collect(),
            sole: !multi,
        };
        self.call_order(call, Asked::Report);
    }

    fn reported(&mut self, kinds: Kinds, answer: Result<OrderAnswer, OrderError>) {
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
                self.order_failed(kinds, &e);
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
            s.order.strain = Strain::new(now);
            tracing::info!("the shared fairshare order decides who goes next");
        }
        let seed = entering || std::mem::take(&mut s.order.seed);
        s.order.on = true;
        s.order.to_end = true;
        s.order.reported = now;
        s.order.line = reply.line;
        // Not the highest ever: a server that lost everything may count anew.
        s.order.collected = reply.turn;
        s.order.muted_until = after(now, reply.mute_ms);
        s.order.next_poll = None;
        s.order.more = 0;
        let slots = std::mem::take(&mut s.deferred);
        self.apply_mode();
        self.unblock_all();
        for slot in slots {
            self.spawn_release(slot);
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
        for _ in s.order.ended.drain(..) {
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
        for key in self.pools.keys() {
            self.publish_model_load(key);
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

    fn replied(&mut self, asked: Asked, reply: OrderReply) {
        let mut arrivals = Vec::new();
        match asked {
            Asked::Turn { arrived, ended, .. } => {
                for (pool, ids) in arrived {
                    if let Some(pool) = self.pools.get_mut(&pool) {
                        pool.lined_up(&ids, reply.line);
                    }
                    arrivals.extend(ids);
                }
                for Ended {
                    key,
                    id,
                    at,
                    ran,
                    slots,
                } in ended
                {
                    if let Some(pool) = self.pools.get_mut(&key) {
                        pool.note_settled(id, reply.now);
                    }
                    if let Some(s) = self.shared.as_mut().filter(|_| ran > 0.0) {
                        s.order.strain.given_back(key, ran, slots, at.elapsed());
                    }
                }
            }
            Asked::Seed { pool } => {
                if let Some(pool) = self.pools.get_mut(&pool) {
                    pool.line.seeding = false;
                }
            }
            Asked::Report => {}
        }
        if let Some(s) = self.shared.as_mut() {
            // Answers may overtake each other; lines are numbered upwards.
            let new = reply.line > s.order.line;
            if new {
                s.order.line = reply.line;
                s.order.muted_until = after(Instant::now(), reply.mute_ms);
                let muted = &self.stats.order.muted_ms;
                muted.fetch_add(reply.mute_ms, Ordering::Relaxed);
            }
            // The requests of this call may have joined a line that has
            // ended since.
            let line = s.order.line;
            // What was on offer before is in this answer.
            s.order.collected = s.order.collected.max(reply.turn);
            s.order.poked = s.order.poked.filter(|turn| *turn > reply.turn);
            if new || (reply.line != line && !arrivals.is_empty()) {
                self.line_is(line);
            }
        }
        self.take_counts(&reply);
        self.take_grants(&reply, &arrivals);
        self.poll_if_more(&reply);
    }

    fn take_counts(&mut self, reply: &OrderReply) {
        if let Some(s) = self.shared.as_mut() {
            s.cluster_in_flight = Some(reply.global);
        }
        for counts in &reply.pools {
            let Some(key) = PoolKey::from_slot_id(&counts.pool) else {
                continue;
            };
            self.count(&key, counts);
        }
    }

    /// How full `key`'s pool is in the cluster, and who waits there.
    fn count(&mut self, key: &PoolKey, counts: &OrderCounts) {
        if let Some(pool) = self.pools.get_mut(key) {
            pool.cluster_in_flight = Some(counts.slots);
            pool.line.queue = Some(ClusterQueue::of(counts));
            self.publish_model_load(key);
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
        self.give_back(key, release, None);
    }

    /// With the next call. The number its bill is to be noted under.
    fn give_back(&mut self, key: &PoolKey, release: OrderRelease, arrived: Option<Instant>) -> u64 {
        let id = self.next_op_id;
        self.next_op_id += 1;
        let of = Ended {
            key: key.clone(),
            id,
            at: Instant::now(),
            ran: match release.end {
                OrderEnd::Settle { held_ms, .. } | OrderEnd::Pardon { held_ms } => held_ms,
                OrderEnd::Undo => 0.0,
            },
            slots: release.slots,
        };
        if let Some(s) = self.shared.as_mut() {
            s.order.ended.push_back(Ending {
                of,
                release,
                arrived,
            });
        }
        id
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
        if pause == 0 {
            s.order.poll = true;
        } else {
            s.order.next_poll = Some(Instant::now() + Duration::from_millis(pause));
        }
    }

    // ---- releases -------------------------------------------------------------

    /// A request has ended here: give its slot back to the order, or let it
    /// keep the slot for its session.
    pub(super) fn finish(&mut self, key: &PoolKey, ended: Finished) {
        let Finished {
            run,
            end,
            bill,
            hold,
        } = ended;
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(pool) = self.pools.get_mut(key) {
            pool.release(run.tenant, run.key, run.slots);
        }
        let (hold, arrived) = hold.unzip();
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
            hold,
        };
        let id = self.give_back(key, release, arrived);
        if let Some(pool) = self.pools.get_mut(key) {
            // It may be the last thing that happens here.
            if !pool.is_idle() {
                pool.note_ended(id, &run, bill);
            }
            pool.settle_idle();
        }
        self.publish_model_load(key);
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
        if !self.ordered() || self.quiescing() {
            return;
        }
        let now = Instant::now();
        let queued = self.queued_total > 0;
        if let Some(s) = self.shared.as_mut() {
            if s.order.muted_until.is_some_and(|t| t <= now) {
                s.order.muted_until = None;
            }
            if queued && s.order.next_poll.is_none() {
                s.order.next_poll = Some(now + s.order.poll_pause());
            }
        }
        while self.may_call(now) && self.send_turn(now) {}
        let held_up = !self.may_call(now) && self.has_news();
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        s.order.strain.holds_up(now, held_up);
        let may_leave = s.config.order_yields;
        if let Some(rate) = s.order.strain.too_much(now).filter(|_| may_leave) {
            self.leave_overloaded(now, rate);
            self.maybe_start_reconcile();
        }
    }

    /// Whether there is something to say, apart from who leaves the line.
    /// Background work that waits for room on the servers is not: no call
    /// would take it along.
    fn has_news(&self) -> bool {
        let Some(o) = self.shared.as_ref().map(|s| &s.order) else {
            return false;
        };
        let could = |key| self.pools.get(key).is_some_and(Pool::could_send);
        o.poll || o.poked.is_some() || !o.ended.is_empty() || o.to_send.iter().any(could)
    }

    /// Whether another call may be under way beside those that are.
    fn may_call(&self, now: Instant) -> bool {
        let at_once = self.shared.as_ref().map_or(1, |s| s.config.order_calls);
        self.under_way(now) < at_once.max(1)
    }

    /// Calls under way that count. One that takes far longer than usual does
    /// not: if its answer is lost, others would wait a second for nothing.
    fn under_way(&self, now: Instant) -> usize {
        self.shared.as_ref().map_or(0, |s| {
            let o = &s.order;
            let counts = |call: &&Open| call.epoch == o.epoch && now < call.sent + o.patience();
            o.open.values().filter(counts).count()
        })
    }

    /// Tell the order in one call what there is to tell. Whether there was
    /// anything.
    fn send_turn(&mut self, now: Instant) -> bool {
        let Some(s) = self.shared.as_ref() else {
            return false;
        };
        if s.order.new_limits || s.order.poll {
            if let Some(call) = self.news(now) {
                let (arrived, ended) = Default::default();
                self.call_turn(call, POLL, arrived, ended);
                return true;
            }
        }
        let mut kinds = 0;
        let (mut all, mut ended) = (OrderExchange::default(), Vec::new());
        let Some(s) = self.shared.as_mut() else {
            return false;
        };
        let due = s.order.poll || s.order.poked.is_some();
        for ending in s
            .order
            .ended
            .drain(..s.order.ended.len().min(ENDS_PER_CALL))
        {
            let mut release = ending.release;
            if let (Some(hold), Some(arrived)) = (&mut release.hold, ending.arrived) {
                hold.arrived_ago = now.saturating_duration_since(arrived);
            }
            all.ended.push(release);
            ended.push(ending.of);
            kinds |= RELEASE;
        }
        for pool in self.pools.values_mut() {
            let left = SAID_PER_CALL.saturating_sub(all.ended.len() + all.gone.len());
            let leaving = &mut pool.line.leaving;
            all.gone.extend(leaving.drain(..leaving.len().min(left)));
        }
        if !all.gone.is_empty() {
            kinds |= LEAVE;
        }
        let said = all.ended.len() + all.gone.len();
        let arrived =
            self.gather_arrivals(SAID_PER_CALL.saturating_sub(said), now, &mut all.arrived);
        if !arrived.is_empty() {
            kinds |= ARRIVE;
        }
        if kinds == 0 && !due {
            return false;
        }
        let call = match (all.ended.len(), all.gone.is_empty(), all.arrived.len()) {
            (0, true, 0) => {
                kinds = POLL;
                OrderCall::Poll {
                    configs: Vec::new(),
                    starving: Vec::new(),
                    starving_for: STARVING_FOR,
                }
            }
            (1, true, 0) => OrderCall::Release(Box::new(all.ended.remove(0))),
            (0, false, 0) => OrderCall::Leave(all.gone),
            (0, true, 1) => {
                let only = all.arrived.remove(0);
                OrderCall::Arrive {
                    pool: only.pool,
                    config: only.config,
                    waiters: only.waiters,
                }
            }
            _ => OrderCall::Exchange(Box::new(all)),
        };
        self.call_turn(call, kinds, arrived, ended);
        true
    }

    /// Any call collects what is on offer.
    fn call_turn(
        &mut self,
        call: OrderCall,
        kinds: Kinds,
        arrived: Vec<(PoolKey, Vec<u64>)>,
        ended: Vec<Ended>,
    ) {
        if let Some(s) = self.shared.as_mut() {
            s.order.poked = None;
            s.order.poll = false;
        }
        let asked = Asked::Turn {
            kinds,
            arrived,
            ended,
        };
        self.call_order(call, asked);
    }

    /// Put up to `most` requests that wait into `arrivals`, a pool after the
    /// other; which they are.
    fn gather_arrivals(
        &mut self,
        mut most: usize,
        now: Instant,
        arrivals: &mut Vec<OrderArrivals>,
    ) -> Vec<(PoolKey, Vec<u64>)> {
        let mut arrived = Vec::new();
        let ceiling = self.capacity.max_in_flight();
        let Some(s) = self.shared.as_mut() else {
            return arrived;
        };
        if s.order.muted_until.is_some() {
            return arrived;
        }
        let mut pools = std::mem::take(&mut s.order.to_send);
        let mut taken = 0;
        for key in &pools {
            if most == 0 {
                break;
            }
            taken += 1;
            let Some(pool) = self.pools.get_mut(key) else {
                continue;
            };
            if pool.line.seeding || !pool.to_send() {
                continue;
            }
            let waiters = pool.next_arrivals(most, now);
            if waiters.is_empty() {
                continue;
            }
            most -= waiters.len();
            let config = pool.order_config(ceiling);
            pool.line.sent = Some(config.clone());
            arrived.push((key.clone(), waiters.iter().map(|w| w.id).collect()));
            arrivals.push(OrderArrivals {
                pool: key.slot_id(),
                config,
                waiters,
            });
        }
        // Those that had no turn go first in the next call.
        pools.rotate_left(taken);
        pools.retain(|key| self.pools.get(key).is_some_and(Pool::to_send));
        if let Some(s) = self.shared.as_mut() {
            s.order.to_send = pools;
        }
        arrived
    }

    /// A slot is on offer here, by the number `turn`.
    pub(super) fn poked(&mut self, turn: Option<u64>) {
        if !self.ordered() || self.quiescing() {
            // The report collects them.
            return;
        }
        if let Some(s) = self.shared.as_mut() {
            // An answer may overtake the poke.
            if turn.is_some_and(|turn| turn <= s.order.collected) {
                return;
            }
            s.order.poked = s.order.poked.max(Some(turn.unwrap_or(u64::MAX)));
        }
        self.dispatch_all();
    }

    /// Limits may have changed.
    pub(super) fn new_limits(&mut self) {
        if let Some(s) = self.shared.as_mut().filter(|s| s.order.on) {
            s.order.new_limits = true;
        }
    }

    /// The call for what only a poll can say: pools whose limits are others
    /// than were sent, and those where a request has waited too long to go on
    /// yielding to held slots.
    fn news(&mut self, now: Instant) -> Option<OrderCall> {
        let ceiling = self.capacity.max_in_flight();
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
        if let Some(s) = self.shared.as_mut() {
            s.order.new_limits = false;
        }
        (configs.len() + starving.len() > 0).then_some(OrderCall::Poll {
            configs,
            starving,
            starving_for: STARVING_FOR,
        })
    }

    /// When the order next needs attention.
    pub(super) fn order_deadline(&self) -> Option<Instant> {
        let s = self.shared.as_ref()?;
        let back = s.order.out_until;
        if !self.ordered() || self.quiescing() {
            return back;
        }
        let poll = s.order.next_poll.filter(|_| !s.order.poll);
        // What waits for a call that takes too long.
        let o = &s.order;
        let calls = o.open.values().filter(|call| call.epoch == o.epoch);
        let late = calls.map(|call| call.sent + o.patience());
        let late = late.filter(|t| *t > Instant::now()).min();
        let late = late.filter(|_| self.has_news());
        let look = (self.queued_total > 0).then_some(s.order.next_look);
        let copy = (self.in_flight + self.queued_total > 0 && s.order.copies == 0)
            .then_some(s.order.next_copy);
        [back, poll, late, look, copy, s.order.muted_until]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn order_timer(&mut self, now: Instant) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if s.order.out_until.is_some_and(|t| t <= now) && s.order.still_too_much(now) {
            s.order.out_until = Some(now + s.config.order_rest / OVERLOAD_REST);
        }
        if s.order.out_until.is_some_and(|t| t <= now) {
            s.order.out_until = None;
            let part = PartState::TakesPart as u8;
            self.stats.order.part.store(part, Ordering::Relaxed);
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
        let poll = !s.order.poll && s.order.next_poll.is_some_and(|t| t <= now);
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
        let queued = self.queued_total > 0;
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        if !queued && s.order.more == 0 {
            s.order.next_poll = None;
            return;
        }
        let just_called = s
            .order
            .last_call
            .is_some_and(|t| now.saturating_duration_since(t) < JUST_CALLED);
        s.order.next_poll = queued.then(|| now + s.order.poll_pause());
        if !just_called || s.order.more > 0 || !s.order.listening || news {
            s.order.poll = true;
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
        // Some at a time, going on after the last one.
        let last = s.order.last_copied.as_ref().map(PoolKey::slot_id);
        let start = last.map_or(0, |last| keys.partition_point(|key| key.slot_id() <= last));
        let some = keys[start..].iter().chain(&keys[..start]).take(COPIES);
        let some: Vec<PoolKey> = some.map(|key| (*key).clone()).collect();
        s.order.last_copied = some.last().cloned();
        let mut ids = 0;
        for pool in some {
            let (tenants, keys) = self.pools[&pool].members();
            ids += tenants.len() + keys.len();
            self.read_usage(pool, tenants, keys);
        }
        if let Some(s) = self.shared.as_mut() {
            s.order.next_copy = now + COPY_EVERY * ids.div_ceil(COPY_IDS).clamp(1, 10) as u32;
        }
    }

    /// Read who waits in the cluster in these full pools, which nobody here
    /// uses.
    pub(super) fn read_lines(&mut self, pools: Vec<PoolKey>) {
        if self.ordered() {
            for pool in pools.into_iter().take(COPIES) {
                self.read_usage(pool, Vec::new(), Vec::new());
            }
        }
    }

    fn read_usage(&mut self, pool: PoolKey, tenants: Vec<Uuid>, keys: Vec<Uuid>) {
        let (id, algorithm) = (pool.slot_id(), self.algorithm);
        if let Some(s) = self.shared.as_mut() {
            s.order.copies += 1;
            let backend = s.backend.clone();
            let (tx, timeout) = (self.ctl_tx.clone(), s.config.op_timeout);
            tokio::spawn(async move {
                let ask = |tenants, keys| {
                    let fut = backend.order_usage(algorithm, id.clone(), tenants, keys);
                    answered(timeout, fut)
                };
                let usage = in_parts(tenants, keys, ask).await.map(Box::new);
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
        let (Ok(usage), true) = (usage, on) else {
            return;
        };
        self.count(pool, &usage.counts);
        if let Some(pool) = self.pools.get_mut(pool).filter(|p| !p.is_idle()) {
            pool.set_copy(*usage);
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
    fn faults_of(&mut self, kinds: Kinds) -> impl Iterator<Item = &mut u32> {
        let of = move |(i, _): &(usize, &mut u32)| kinds & 1 << i != 0;
        self.faults
            .iter_mut()
            .enumerate()
            .filter(of)
            .map(|(_, n)| n)
    }

    /// How long a call may take before others no longer wait for it.
    fn patience(&self) -> Duration {
        PATIENCE.max(self.strain.usual() * 4)
    }

    /// Out of the order as it was too much for the backend: whether it would
    /// be so again, going by how many requests have ended since the last look.
    fn still_too_much(&mut self, now: Instant) -> bool {
        let Some(over) = self.overload.as_mut() else {
            return false;
        };
        let took = now.saturating_duration_since(over.looked).as_secs_f64();
        let rate = (self.ran - over.ended) as f64 / took.max(0.001);
        (over.looked, over.ended) = (now, self.ran);
        now < over.at_latest && rate > over.rate * LESS
    }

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
                ("releases put off", o.ended.len() + s.deferred.len()),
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

fn add_to(list: &mut Vec<(Uuid, usize)>, id: Uuid, by: isize) {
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
