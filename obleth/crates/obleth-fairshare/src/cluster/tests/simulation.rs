//! Gateways that share one order over a network: calls and replies take a
//! random time, replies and pokes get lost, a gateway stands still for a
//! while. Whatever happens the books balance after every call, no limit is
//! passed by a grant, no request is billed twice, and once nobody asks any
//! more everything drains to nothing.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::*;

/// Times in this file are in µs, those of the order in ms.
const MS: u64 = 1_000;
const TIMEOUT: u64 = 1_000 * MS;
const POLL: u64 = 100 * MS;
const BEAT: u64 = 5_000 * MS;
const TTL: u64 = 15_000;

/// Somebody who sends requests one after another.
#[derive(Clone)]
struct Client {
    pool: &'static str,
    group: &'static str,
    tenant: u64,
    key: u64,
    weights: (i64, i64),
    caps: (usize, usize),
    cost: f64,
    slots: usize,
    hold_ms: u64,
    /// The longest pause between two requests.
    gap_ms: u64,
    /// How likely the caller goes before it is served, in percent.
    leaves: u64,
    session: Option<String>,
    roams: bool,
}

#[derive(Clone)]
struct Waiter {
    client: usize,
    arrived: u64,
    hold: Option<String>,
    line: Standing,
    passed: u32,
}

/// Where a waiter stands as far as its gateway knows.
#[derive(Clone, Copy, PartialEq)]
enum Standing {
    Out,
    /// Its arrival is on the way.
    Sent,
    In(u64),
}

struct Running {
    client: usize,
    grant: OrderGrant,
    hold: Option<String>,
    began: u64,
    /// The arrival of what runs.
    arrived: u64,
}

#[derive(Clone)]
enum Ask {
    Arrive(&'static str, Vec<OrderWaiter>),
    Release(u64, Box<OrderRelease>),
    Leave(u64),
    Poll,
    Report(Vec<PoolHoldings>),
}

#[derive(Default)]
struct Gateway {
    epoch: u64,
    line: u64,
    mute_until: u64,
    frozen_until: u64,
    /// A report is on its way; other calls wait for it.
    reporting: bool,
    later: Vec<Ask>,
    waiting: BTreeMap<u64, Waiter>,
    running: BTreeMap<u64, Running>,
    /// Calls not answered yet.
    open: HashSet<u64>,
    /// Calls and replies of one gateway keep their order.
    sent: u64,
    heard: u64,
}

enum Event {
    Reach(usize, u64, u64, Ask),
    Answer(usize, u64, u64, Ask, OrderAnswer),
    Timeout(usize, u64, u64),
    Poke(usize),
    Tick(usize),
    Beat(usize),
    Request(usize, usize),
    Done(usize, u64),
    Gone(usize, u64),
    LineUp(usize),
    Report(usize),
}

#[derive(Default, Debug)]
pub(super) struct Tally {
    pub(super) grants: usize,
    pub(super) lapses: usize,
    pub(super) undone: usize,
    pub(super) reports: usize,
    pub(super) traded: usize,
    pub(super) passed_on: usize,
}

struct Net {
    c: ClusterOrder,
    algorithm: FairshareAlgorithm,
    dice: Dice,
    now: u64,
    events: BTreeMap<u64, Event>,
    at: BinaryHeap<Reverse<(u64, u64)>>,
    last: u64,
    gateways: Vec<Gateway>,
    clients: Vec<Client>,
    configs: Vec<(&'static str, OrderConfig)>,
    /// The mean time one way, in µs.
    trip: u64,
    lose_poke: u64,
    lose_reply: u64,
    hold_ms: u64,
    stop: u64,
    /// Slots by pool that requests really run in, and the most so far.
    busy: HashMap<&'static str, usize>,
    peak: HashMap<&'static str, usize>,
    billed: HashSet<u64>,
    tally: Tally,
}

fn name(gateway: usize) -> String {
    // Their order as text is not that of a dictionary.
    ["gw-B", "gw-a", "gw_a"][gateway].into()
}

impl Net {
    fn after(&mut self, us: u64, event: Event) {
        self.last += 1;
        self.events.insert(self.last, event);
        self.at.push(Reverse((self.now + us, self.last)));
    }

    fn one_way(&mut self) -> u64 {
        let part = -(1.0 - self.dice.part()).max(1e-9).ln();
        (self.trip as f64 * (0.5 + 0.5 * part)) as u64
    }

    fn by(&self, g: usize, epoch: u64) -> OrderCaller {
        OrderCaller {
            gateway: name(g),
            algorithm: self.algorithm,
            epoch,
        }
    }

    fn run(&mut self, until: u64) {
        while let Some(Reverse((at, id))) = self.at.peek().copied() {
            if at > until {
                break;
            }
            self.at.pop();
            self.now = at;
            let event = self.events.remove(&id).unwrap();
            self.happen(event);
        }
        self.now = until;
    }

    fn happen(&mut self, event: Event) {
        // What a gateway does itself waits while it stands still.
        let of = match &event {
            Event::Reach(..) => None,
            Event::Answer(g, ..)
            | Event::Timeout(g, ..)
            | Event::Poke(g)
            | Event::Tick(g)
            | Event::Beat(g)
            | Event::Request(g, _)
            | Event::Done(g, _)
            | Event::Gone(g, _)
            | Event::LineUp(g)
            | Event::Report(g) => Some(*g),
        };
        if let Some(until) = of.map(|g| self.gateways[g].frozen_until) {
            if until > self.now {
                self.after(until - self.now, event);
                return;
            }
        }
        match event {
            Event::Reach(g, call, epoch, ask) => self.reach(g, call, epoch, ask),
            Event::Answer(g, call, epoch, ask, answer) => self.answer(g, call, epoch, ask, answer),
            Event::Timeout(g, call, epoch) => {
                let gw = &self.gateways[g];
                if gw.open.contains(&call) && gw.epoch == epoch {
                    self.report(g);
                }
            }
            Event::Poke(g) => self.ask(g, Ask::Poll),
            Event::Tick(g) => {
                if !self.gateways[g].waiting.is_empty() {
                    self.line_up(g);
                    self.ask(g, Ask::Poll);
                }
                let wait = POLL + self.dice.roll(POLL / 2);
                self.after(wait, Event::Tick(g));
            }
            Event::Beat(g) => {
                let algorithm = self.algorithm;
                self.c.heartbeat(&name(g), algorithm, self.now / MS, TTL);
                self.poke();
                self.after(BEAT, Event::Beat(g));
            }
            Event::Request(g, client) => self.request(g, client),
            Event::Done(g, run) => self.done(g, run),
            Event::Gone(g, id) => {
                if let Some(w) = self.gateways[g].waiting.remove(&id) {
                    self.ask(g, Ask::Leave(id));
                    self.request(g, w.client);
                }
            }
            Event::LineUp(g) => self.line_up(g),
            Event::Report(g) => self.report(g),
        }
    }

    // ---- calls --------------------------------------------------------------

    fn ask(&mut self, g: usize, ask: Ask) {
        if self.gateways[g].reporting {
            self.gateways[g].later.push(ask);
        } else {
            self.send(g, ask);
        }
    }

    fn send(&mut self, g: usize, ask: Ask) {
        self.last += 1;
        let call = self.last;
        let trip = self.one_way();
        let gw = &mut self.gateways[g];
        gw.open.insert(call);
        gw.sent = gw.sent.max(self.now + trip);
        let (wait, epoch) = (gw.sent - self.now, gw.epoch);
        self.after(wait, Event::Reach(g, call, epoch, ask));
        self.after(TIMEOUT, Event::Timeout(g, call, epoch));
    }

    fn reach(&mut self, g: usize, call: u64, epoch: u64, ask: Ask) {
        let (by, now) = (self.by(g, epoch), self.now / MS);
        let answer = match &ask {
            Ask::Arrive(pool, waiters) => {
                let config = self.config(pool);
                self.c.arrive(&by, now, pool, &config, waiters)
            }
            Ask::Release(run, r) => {
                let answer = self.c.release(&by, now, r);
                if answer.is_ok() {
                    assert!(self.billed.insert(*run), "a request is billed once");
                }
                answer
            }
            Ask::Leave(id) => self.c.leave(&by, now, &[*id]),
            Ask::Poll => self.c.poll(&by, now, &[], &[], 0, &[]),
            Ask::Report(holdings) => self.c.reconcile(&by, now, holdings, false),
        };
        self.c.check();
        self.poke();
        if self.dice.roll(1_000) < self.lose_reply {
            return;
        }
        let trip = self.one_way();
        let gw = &mut self.gateways[g];
        gw.heard = gw.heard.max(self.now + trip);
        let wait = gw.heard - self.now;
        self.after(wait, Event::Answer(g, call, epoch, ask, answer));
    }

    fn config(&self, pool: &str) -> OrderConfig {
        let found = self.configs.iter().find(|(p, _)| *p == pool);
        found.unwrap().1.clone()
    }

    fn poke(&mut self) {
        for (gateway, _) in self.c.take_pokes() {
            let g = (0..self.gateways.len()).find(|g| name(*g) == gateway);
            if self.dice.roll(100) >= self.lose_poke {
                let trip = self.one_way();
                self.after(trip, Event::Poke(g.unwrap()));
            }
        }
    }

    fn answer(&mut self, g: usize, call: u64, epoch: u64, ask: Ask, answer: OrderAnswer) {
        let gw = &mut self.gateways[g];
        if !gw.open.remove(&call) || gw.epoch != epoch {
            return;
        }
        let reply = match answer {
            Ok(reply) => reply,
            Err(OrderRefusal::NotLive) if gw.reporting => {
                return self.after(100 * MS, Event::Report(g));
            }
            Err(_) => return self.report(g),
        };
        let now = self.now;
        if let Ask::Report(_) = ask {
            gw.reporting = false;
        }
        if reply.line != gw.line {
            gw.line = reply.line;
            gw.mute_until = now + reply.mute_ms * MS;
        }
        if let Ask::Arrive(_, waiters) = &ask {
            for w in waiters {
                if let Some(waiter) = gw.waiting.get_mut(&w.id) {
                    waiter.line = Standing::In(reply.line);
                }
            }
        }
        for grant in reply.grants {
            self.granted(g, grant);
        }
        if let Ask::Report(_) = ask {
            for ask in std::mem::take(&mut self.gateways[g].later) {
                self.ask(g, ask);
            }
        }
        let wait = self.gateways[g].mute_until.saturating_sub(self.now);
        if wait > 0 {
            self.after(wait, Event::LineUp(g));
        }
        self.line_up(g);
        if reply.more {
            self.ask(g, Ask::Poll);
        }
    }

    /// Something is in doubt: start over with what runs here.
    fn report(&mut self, g: usize) {
        self.tally.reports += 1;
        let gw = &mut self.gateways[g];
        gw.epoch += 1;
        gw.reporting = true;
        gw.open.clear();
        // Releases still to be sent are sent after it, everything else is
        // told anew.
        gw.later.retain(|ask| matches!(ask, Ask::Release(..)));
        for w in gw.waiting.values_mut() {
            w.line = Standing::Out;
        }
        let holdings = self.holdings(g);
        self.send(g, Ask::Report(holdings));
    }

    fn holdings(&self, g: usize) -> Vec<PoolHoldings> {
        let gw = &self.gateways[g];
        let mut pools: BTreeMap<String, PoolHoldings> = BTreeMap::new();
        let mut add = |pool: &str, tenant: Uuid, key: Uuid, slots: usize| {
            let h = pools.entry(pool.to_string()).or_default();
            h.pool = pool.to_string();
            h.in_flight += 1;
            h.slots += slots;
            for (list, id) in [(&mut h.tenants, tenant), (&mut h.keys, key)] {
                match list.iter_mut().find(|(known, _)| *known == id) {
                    Some((_, n)) => *n += 1,
                    None => list.push((id, 1)),
                }
            }
        };
        for r in gw.running.values() {
            let r = &r.grant;
            add(&r.pool, r.tenant, r.key, r.slots);
        }
        for ask in &gw.later {
            if let Ask::Release(_, r) = ask {
                add(&r.pool, r.tenant, r.key, r.slots);
            }
        }
        pools.into_values().collect()
    }

    // ---- requests -----------------------------------------------------------

    fn request(&mut self, g: usize, client: usize) {
        if self.now >= self.stop {
            return;
        }
        self.last += 1;
        let id = self.last;
        let waiter = Waiter {
            client,
            arrived: self.now,
            hold: self.clients[client].session.clone(),
            line: Standing::Out,
            passed: 0,
        };
        self.gateways[g].waiting.insert(id, waiter);
        self.line_up(g);
        if self.dice.roll(100) < self.clients[client].leaves {
            let wait = self.dice.roll(60 * MS);
            self.after(wait, Event::Gone(g, id));
        }
    }

    /// Send the arrival of everyone who is not in the gateway's line.
    fn line_up(&mut self, g: usize) {
        let now = self.now;
        let gw = &mut self.gateways[g];
        if gw.reporting || gw.mute_until > now || gw.epoch == 0 {
            return;
        }
        let mut pools: BTreeMap<&'static str, Vec<OrderWaiter>> = BTreeMap::new();
        for (id, w) in &mut gw.waiting {
            let line = match w.line {
                Standing::Sent => continue,
                Standing::In(line) if line == gw.line => continue,
                Standing::In(line) => line,
                Standing::Out => 0,
            };
            w.line = Standing::Sent;
            let c = &self.clients[w.client];
            pools.entry(c.pool).or_default().push(OrderWaiter {
                id: *id,
                line,
                age_ms: (now - w.arrived) / MS,
                cost: c.cost,
                slots: c.slots,
                group: c.group.into(),
                group_weight: c.weights.0,
                tenant: super::id(c.tenant),
                tenant_weight: c.weights.1,
                tenant_cap: c.caps.0,
                key: super::id(c.key),
                key_weight: 1,
                key_cap: c.caps.1,
                hold: w.hold.clone(),
            });
        }
        for (pool, waiters) in pools {
            self.ask(g, Ask::Arrive(pool, waiters));
        }
    }

    fn granted(&mut self, g: usize, grant: OrderGrant) {
        let gw = &mut self.gateways[g];
        let Some(w) = gw.waiting.get_mut(&grant.id) else {
            // It left, or runs already.
            self.tally.undone += 1;
            self.last += 1;
            let r = back(&grant, OrderEnd::Undo);
            return self.ask(g, Ask::Release(self.last, Box::new(r)));
        };
        // A session's step may go first: the two trade tickets.
        let id = grant.id;
        if w.hold.is_none() && w.passed < 3 {
            w.passed += 1;
            let session = gw.waiting.iter().find(|(_, other)| {
                let c = &self.clients[other.client];
                other.hold.is_some()
                    && other.line != Standing::Out
                    && c.pool == grant.pool
                    && super::id(c.key) == grant.key
                    && super::id(c.tenant) == grant.tenant
                    && c.slots == grant.slots
            });
            if let Some(other) = session.map(|(id, _)| *id) {
                self.tally.traded += 1;
                let mut first = gw.waiting.remove(&id).unwrap();
                let mut second = gw.waiting.remove(&other).unwrap();
                std::mem::swap(&mut first.arrived, &mut second.arrived);
                std::mem::swap(&mut first.hold, &mut second.hold);
                std::mem::swap(&mut first.line, &mut second.line);
                gw.waiting.insert(other, first);
                gw.waiting.insert(id, second);
            }
        }
        let w = gw.waiting.remove(&id).unwrap();
        self.tally.grants += 1;
        self.last += 1;
        let c = &self.clients[w.client];
        let busy = self.busy.entry(c.pool).or_default();
        *busy += c.slots;
        let peak = self.peak.entry(c.pool).or_default();
        *peak = (*peak).max(*busy);
        let run = Running {
            client: w.client,
            hold: c.session.clone(),
            grant,
            began: self.now,
            arrived: w.arrived,
        };
        let wait = (c.hold_ms * MS) * (900 + self.dice.roll(200)) / 1_000;
        self.gateways[g].running.insert(self.last, run);
        self.after(wait, Event::Done(g, self.last));
    }

    fn done(&mut self, g: usize, id: u64) {
        let r = self.gateways[g].running.remove(&id).unwrap();
        let c = self.clients[r.client].clone();
        *self.busy.get_mut(c.pool).unwrap() -= c.slots;
        let held_ms = (self.now - r.began) as f64 / MS as f64;
        let end = match self.dice.roll(10) {
            0 => OrderEnd::Pardon { held_ms },
            _ => OrderEnd::Settle {
                held_ms,
                cost: c.cost,
            },
        };
        let mut release = back(&r.grant, end);
        release.hold = r.hold.filter(|_| self.hold_ms > 0).map(|id| SlotHold {
            id,
            ttl: std::time::Duration::from_millis(self.hold_ms),
            max_held: 2,
            arrived_ago: std::time::Duration::from_micros(self.now - r.arrived),
            remember: std::time::Duration::from_secs(5),
            max_run: 3,
        });
        self.ask(g, Ask::Release(id, Box::new(release)));
        let to = if c.roams {
            self.dice.roll(self.gateways.len() as u64) as usize
        } else {
            g
        };
        let gap = self.dice.roll(c.gap_ms * MS + 1);
        self.after(gap, Event::Request(to, r.client));
    }
}

/// One random cluster and what happens to it.
fn live_through(seed: u64) -> Tally {
    let mut dice = Dice(seed * 104_729 + 7);
    let algorithm = dice.one(&[H, W]);
    let (cap, ceiling) = (dice.one(&[1, 2, 5, 12]), dice.one(&[3, 8, 4_096]));
    let model = OrderConfig {
        cap,
        model_cap: cap,
        floor: (cap / 5).max(1),
        global_cap: ceiling,
        global_share: ceiling,
    };
    let mut configs = vec![("m:m", model.clone())];
    configs.push((
        "m:n",
        OrderConfig {
            cap: 3,
            model_cap: 3,
            floor: 1,
            ..model.clone()
        },
    ));
    if dice.roll(2) == 0 {
        let cap = (cap / 2).max(1);
        configs.push(("b:m", OrderConfig { cap, ..model }));
    }
    let gateways = dice.one(&[2, 3]);
    let mut net = Net {
        c: ClusterOrder::default(),
        algorithm,
        now: 1_000_000 * MS,
        events: BTreeMap::new(),
        at: BinaryHeap::new(),
        last: 0,
        gateways: (0..gateways).map(|_| Gateway::default()).collect(),
        clients: Vec::new(),
        trip: dice.one(&[100, 500, 3_000]),
        lose_poke: dice.one(&[0, 10, 100]),
        lose_reply: dice.one(&[0, 0, 10]),
        hold_ms: dice.one(&[0, 30, 200]),
        stop: 0,
        busy: HashMap::new(),
        peak: HashMap::new(),
        billed: HashSet::new(),
        tally: Tally::default(),
        configs,
        dice: Dice(0),
    };
    let start = net.now;
    net.stop = start + 2_500 * MS;
    for g in 0..gateways {
        net.c.set_listening(&name(g), true);
        net.c.heartbeat(&name(g), algorithm, start / MS, TTL);
        let wait = dice.roll(BEAT);
        net.after(wait, Event::Beat(g));
        net.after(0, Event::Report(g));
        net.after(dice.roll(POLL), Event::Tick(g));
    }
    let join = |net: &mut Net, dice: &mut Dice, client: Client, loops: u64| {
        let g = dice.roll(gateways as u64) as usize;
        for i in 0..loops {
            let mut client = client.clone();
            if i > 0 {
                client.session = None;
            }
            net.clients.push(client);
            net.after(dice.roll(MS), Event::Request(g, net.clients.len() - 1));
        }
    };
    for _ in 0..2 + dice.roll(8) {
        let pools: Vec<&'static str> = net.configs.iter().map(|(p, _)| *p).collect();
        let pool = dice.one(&pools);
        let tenant = 1 + dice.roll(4);
        let client = Client {
            pool,
            group: dice.one(&["g1", "g2"]),
            tenant,
            key: dice.one(&[101, 102, 103, 10 * tenant, 10 * tenant]),
            weights: (dice.one(&[1, 3]), dice.one(&[1, 3])),
            caps: (dice.one(&[0, 0, 0, 1, 3]), dice.one(&[0, 0, 0, 1, 2])),
            cost: dice.one(&[10.0, 1000.0]),
            slots: if pool == "b:m" {
                dice.one(&[1, 1, 2])
            } else {
                1
            },
            hold_ms: dice.one(&[1, 20, 90]),
            gap_ms: dice.one(&[0, 0, 40]),
            leaves: dice.one(&[0, 0, 30]),
            session: None,
            roams: false,
        };
        let loops = dice.one(&[1, 2, 8]);
        join(&mut net, &mut dice, client, loops);
    }
    if dice.roll(10) < 6 {
        let step = Client {
            pool: "m:m",
            group: "g1",
            tenant: 9,
            key: 90,
            weights: (1, 1),
            caps: (0, 0),
            cost: 100.0,
            slots: 1,
            hold_ms: 15,
            gap_ms: 0,
            leaves: 0,
            session: None,
            roams: false,
        };
        for x in 0..3 {
            let step = Client {
                session: Some(format!("m:m|s{x}")),
                gap_ms: dice.one(&[0, 20]),
                roams: dice.roll(2) == 0,
                ..step.clone()
            };
            join(&mut net, &mut dice, step, 1);
        }
        join(&mut net, &mut dice, step, 4);
    }
    let mut frozen = 0;
    if dice.roll(10) < 4 {
        let g = dice.roll(gateways as u64) as usize;
        frozen = dice.one(&[200, 400, 3_000, 17_000]) * MS;
        net.run(start + dice.roll(2_000) * MS);
        net.gateways[g].frozen_until = net.now + frozen;
    }
    net.dice = dice;
    net.run(start + 40_000 * MS);
    assert!(net.c.is_drained(), "seed {seed}: something is left");
    for gw in &net.gateways {
        assert!(
            gw.waiting.is_empty() && gw.running.is_empty(),
            "seed {seed}"
        );
    }
    // Only a gateway whose slots were given away while it stood still may
    // run more than there are.
    if frozen < 9_000 * MS {
        for (pool, config) in &net.configs {
            let peak = net.peak.get(pool).copied().unwrap_or(0);
            assert!(*pool == "b:m" || peak <= config.cap, "seed {seed}: {peak}");
        }
    }
    net.tally.lapses = net.c.lapses;
    net.tally.passed_on = net.c.passed_on;
    net.tally
}

#[test]
fn whatever_the_network_does_everything_is_served_and_drains() {
    let mut sum = Tally::default();
    for t in all_seeds(64, live_through) {
        sum.grants += t.grants;
        sum.lapses += t.lapses;
        sum.undone += t.undone;
        sum.reports += t.reports;
        sum.traded += t.traded;
        sum.passed_on += t.passed_on;
    }
    println!("{sum:?}");
    assert!(sum.grants > 10_000 && sum.reports > 200);
    assert!(sum.lapses > 5 && sum.undone > 20 && sum.traded > 20 && sum.passed_on > 5);
}
