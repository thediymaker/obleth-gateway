//! Gateways that share the order over a network that fails: answers are lost,
//! calls are carried out twice or arrive long after their gateway started
//! over, gateways die with offers and running requests, the clock jumps, and
//! the server loses everything. What must hold is worked out here from what
//! the gateways themselves know, not from the order's own rules:
//!
//! - the totals are the sum of what is held, and what a gateway holds is what
//!   it runs;
//! - no grant passes a limit;
//! - nobody who waits is forgotten, or waits while there is room;
//! - every charge is undone or settled, once.
//!
//! The same calls go to Redis too, which has to answer the same.

use super::*;

/// Gateways that say more than so often in a hundred all at once also say more
/// at a time, and name callers nobody knows.
const MOSTLY: u64 = 50;
const CHAOS_POOLS: [&str; 5] = ["m:a", "b:a", "m:b", "b:b", "u"];

#[derive(Clone, Debug)]
enum Ask {
    Arrive(usize, OrderConfig, Vec<OrderWaiter>),
    Release(OrderRelease),
    Leave(Vec<u64>),
    /// With the models to set aside, and for how long.
    Poll(Vec<(String, OrderConfig)>, Vec<String>, Vec<(String, u64)>),
    Seed(usize, OrderConfig, OrderSeed),
    Report(Vec<PoolHoldings>, bool),
    All(OrderExchange),
}

impl Ask {
    fn ended(&self) -> &[OrderRelease] {
        match self {
            Ask::Release(r) => std::slice::from_ref(r),
            Ask::All(all) => &all.ended,
            _ => &[],
        }
    }

    fn arrived(&self) -> Vec<u64> {
        match self {
            Ask::Arrive(_, _, waiters) => waiters.iter().map(|w| w.id).collect(),
            Ask::All(all) => {
                let waiters = all.arrived.iter().flat_map(|a| &a.waiters);
                waiters.map(|w| w.id).collect()
            }
            _ => Vec::new(),
        }
    }
}

/// What happens to a call on its way.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Fate {
    Fine,
    /// It is carried out, and nobody hears of it.
    AnswerLost,
    /// Carried out twice.
    Twice,
    /// It arrives some time later.
    Late,
}

struct Asked {
    pool: usize,
    waiter: OrderWaiter,
    arrived: u64,
    /// The line it stands in as far as its gateway knows, 0 for none.
    line: u64,
}

struct Node {
    name: String,
    epoch: u64,
    line: u64,
    /// Whether its last calls were carried out is not known.
    doubt: bool,
    muted_until: u64,
    /// The models set aside, as of its last report.
    aside: Vec<String>,
    waiting: BTreeMap<u64, Asked>,
    running: Vec<Running>,
}

/// The state as the text of [`ClusterOrder::dump`], taken apart.
#[derive(Default, Clone)]
struct View {
    totals: BTreeMap<String, usize>,
    held: BTreeMap<String, BTreeMap<String, usize>>,
    by_hold: BTreeMap<String, usize>,
    /// Who waits, by gateway and line, and its number: pool, key and slots.
    waits: BTreeMap<(String, u64), (String, Uuid, usize)>,
    offers: BTreeMap<(String, u64), Bill>,
    lines: BTreeMap<String, u64>,
    limits: BTreeMap<String, [usize; 5]>,
    clocks: BTreeMap<String, f64>,
    /// By pool and id: seq, scope, standing.
    tenants: BTreeMap<(String, Uuid), (u64, String, f64, usize)>,
    /// By pool and id: seq, tenant, standing.
    keys: BTreeMap<(String, Uuid), (u64, Uuid, f64, usize)>,
    prices: BTreeMap<String, [f64; 2]>,
    ledgers: BTreeMap<String, u64>,
    /// The models set aside.
    aside: Vec<String>,
}

/// What a grant was billed, as far as it is checked.
#[derive(Clone, Debug)]
struct Bill {
    pool: String,
    ledger: u64,
    tenant: (Uuid, u64),
    key: (Uuid, u64),
    weights: [f64; 2],
    cost: f64,
}

impl Bill {
    fn of(grant: &OrderGrant) -> Bill {
        let at = &grant.charged;
        Bill {
            pool: grant.pool.clone(),
            ledger: at.ledger,
            tenant: at.tenant,
            key: at.key,
            weights: [at.weights[1], at.weights[2]],
            cost: at.cost,
        }
    }
}

impl View {
    fn of(dump: &BTreeSet<String>) -> View {
        let double = |s: &str| f64::from_bits(u64::from_str_radix(s, 16).unwrap());
        let mut v = View::default();
        for line in dump {
            let w: Vec<&str> = line.split(' ').collect();
            let n = |i: usize| w[i].parse::<u64>().unwrap();
            let id = |i: usize| Uuid::parse_str(w[i]).unwrap();
            let named = |name: &str| {
                let of = |w: &&str| w.strip_prefix(name)?.strip_prefix('=').map(str::to_string);
                w.iter().find_map(of).unwrap()
            };
            match w[0] {
                "total" => {
                    v.totals.insert(w[1].into(), n(2) as usize);
                }
                "held" => {
                    let held = v.held.entry(w[1].into()).or_default();
                    held.insert(w[2].into(), n(3) as usize);
                }
                "held-by-hold" => *v.by_hold.entry(w[2].into()).or_default() += n(3) as usize,
                "shared" => {
                    let aside = named("aside");
                    let names = aside.split_terminator(',');
                    let names = names.map(|a| a.rsplit_once(':').unwrap().0.to_string());
                    v.aside = names.collect();
                }
                "line" => {
                    v.lines.insert(w[1].into(), named("line").parse().unwrap());
                }
                "waits" => {
                    let at = (w[1].to_string(), n(2));
                    v.waits.insert(at, (w[3].into(), id(4), n(8) as usize));
                }
                "offer" => {
                    let bill = Bill {
                        pool: w[4].into(),
                        ledger: n(6),
                        tenant: (id(9), n(10)),
                        key: (id(11), n(12)),
                        weights: [double(w[14]), double(w[15])],
                        cost: double(w[16]),
                    };
                    v.offers.insert((w[1].into(), n(2)), bill);
                }
                "pool" => {
                    let limits = named("limits");
                    let limits = limits.split(',').map(|n| n.parse().unwrap());
                    let limits: Vec<usize> = limits.collect();
                    v.limits.insert(w[1].into(), limits.try_into().unwrap());
                    let clock = named("clocks");
                    let clock = double(clock.split_once(',').unwrap().1);
                    v.clocks.insert(w[1].into(), clock);
                    let ledger = named("ledger").parse().unwrap();
                    v.ledgers.insert(w[1].into(), ledger);
                }
                "group" => {
                    v.clocks.insert(format!("{} {}", w[1], w[2]), double(w[6]));
                }
                "tenant" => {
                    let t = (n(3), w[4].to_string(), double(w[7]), n(9) as usize);
                    v.tenants.insert((w[1].into(), id(2)), t);
                }
                "key" => {
                    let k = (n(3), id(4), double(w[7]), n(8) as usize);
                    v.keys.insert((w[1].into(), id(2)), k);
                }
                "price" => {
                    v.prices.insert(w[1].into(), [double(w[2]), double(w[3])]);
                }
                _ => {}
            }
        }
        v
    }

    fn total(&self, field: &str) -> usize {
        self.totals.get(field).copied().unwrap_or(0)
    }
}

struct Chaos {
    model: ClusterOrder,
    /// Redis, unless this run is of the model alone.
    redis: Option<Both>,
    dice: Dice,
    now: u64,
    algorithm: FairshareAlgorithm,
    nodes: Vec<Node>,
    people: Vec<Person>,
    configs: Vec<OrderConfig>,
    late: Vec<(OrderCaller, Ask)>,
    last_id: u64,
    born: u64,
    listening: BTreeSet<String>,
    view: View,
    log: std::collections::VecDeque<String>,
    seen: BTreeMap<&'static str, usize>,
    /// How often something goes wrong, in 1,000 calls.
    faults: u64,
    /// How often a gateway says all there is in one call, in percent.
    at_once: u64,
    /// Gateways that had a call carried out twice since their last report. A
    /// second release frees somebody else's slot, so until then the counts
    /// are not to be trusted.
    miscounted: BTreeSet<String>,
    served: usize,
    calls: usize,
}

impl Chaos {
    async fn new(seed: u64, store: Option<RedisStore>, faults: u64, at_once: u64) -> Chaos {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x55);
        for _ in 0..5 {
            dice.roll(2);
        }
        let algorithm = if dice.percent(70) { H } else { W };
        let redis = match store {
            Some(store) => Some(Both::new(store, algorithm).await),
            None => None,
        };
        let tenants = dice.one(&[1, 2, 4, 9, 25]);
        let top = dice.one(&[1, 5, 1_000, 1 << 31]);
        let mut people = Vec::new();
        for _ in 0..tenants {
            let (tenant, group) = (uuid(&mut dice), dice.roll(4) as usize);
            let (weight, cap) = (1 + dice.roll(top) as i64, dice.one(&[0, 0, 0, 1, 4]));
            for _ in 0..1 + dice.roll(3) {
                people.push(Person {
                    group,
                    tenant,
                    key: uuid(&mut dice),
                    weights: [
                        1 + (group as u64 * 77 % top) as i64,
                        weight,
                        1 + dice.roll(top) as i64,
                    ],
                    caps: [cap, dice.one(&[0, 0, 0, 1, 2])],
                });
            }
        }
        let global = dice.one(&[4, 12, 1_000]);
        let share = dice.one(&[2, 6, 1_000]);
        let configs = CHAOS_POOLS.map(|pool| {
            let cap = dice.one(&[1, 2, 5, 12]);
            OrderConfig {
                cap: if pool.starts_with("b:") {
                    1 + cap / 2
                } else {
                    cap
                },
                model_cap: cap,
                floor: dice.one(&[0, 0, 1, 2]),
                global_cap: global,
                global_share: share.min(global),
            }
        });
        let mut configs = configs.to_vec();
        // Both pools of a model are of one model.
        for m in [0, 2] {
            configs[m + 1].model_cap = configs[m].cap;
            configs[m + 1].cap = configs[m + 1].cap.min(configs[m].cap);
            configs[m].model_cap = configs[m].cap;
            let floor = configs[m + 1].floor.min(configs[m + 1].cap);
            configs[m + 1].floor = floor;
            configs[m].floor = floor;
        }
        let mut chaos = Chaos {
            model: ClusterOrder::default(),
            redis,
            now: 1_700_000_000_000,
            algorithm,
            nodes: Vec::new(),
            people,
            configs,
            late: Vec::new(),
            last_id: 0,
            born: 0,
            listening: BTreeSet::new(),
            view: View::default(),
            log: Default::default(),
            seen: BTreeMap::new(),
            faults,
            at_once,
            miscounted: BTreeSet::new(),
            served: 0,
            calls: 0,
            dice,
        };
        for _ in 0..1 + chaos.dice.roll(4) {
            chaos.join().await;
        }
        chaos
    }

    fn saw(&mut self, what: &'static str) {
        *self.seen.entry(what).or_default() += 1;
    }

    fn fail(&self, what: &str) -> ! {
        for line in &self.log {
            eprintln!("{line}");
        }
        for line in self.model.dump(self.now) {
            eprintln!("    {line}");
        }
        panic!("{what}");
    }

    fn note(&mut self, line: String) {
        if self.log.len() == 60 {
            self.log.pop_front();
        }
        self.log.push_back(format!("{} {line}", self.now));
    }

    /// A new gateway.
    async fn join(&mut self) {
        self.born += 1;
        let name = format!("gw|{}", self.born);
        self.beat(&name).await;
        if self.dice.percent(60) {
            self.listen(&name).await;
        }
        self.nodes.push(Node {
            name,
            epoch: 0,
            line: 0,
            doubt: true,
            muted_until: 0,
            aside: Vec::new(),
            waiting: BTreeMap::new(),
            running: Vec::new(),
        });
    }

    async fn listen(&mut self, name: &str) {
        // Redis' own list of who listens is tested by the other driver.
        if self.redis.is_none() {
            self.model.set_listening(name, true);
            self.listening.insert(name.into());
        }
    }

    async fn beat(&mut self, name: &str) {
        self.note(format!("beat {name}"));
        let live = self.model.heartbeat(name, self.algorithm, self.now, TTL);
        if let Some(both) = &mut self.redis {
            both.now = self.now;
            both.set_clock().await;
            let ttl = Duration::from_millis(TTL);
            let store = both.store.clone();
            let beat = store.slot_order_heartbeat(&both.keys, name, self.algorithm, ttl);
            assert_eq!(live, beat.await.unwrap().untimed());
        }
        self.look(None, &[]);
    }

    async fn call(&mut self, by: &OrderCaller, ask: &Ask) -> OrderAnswer {
        self.calls += 1;
        self.note(format!("{} e{} {ask:?}", by.gateway, by.epoch));
        let (m, now) = (&mut self.model, self.now);
        let answer = match ask {
            Ask::Arrive(p, config, waiters) => m.arrive(by, now, CHAOS_POOLS[*p], config, waiters),
            Ask::Release(r) => m.release(by, now, r),
            Ask::Leave(ids) => m.leave(by, now, ids),
            Ask::Poll(configs, starving, aside) => m.poll(by, now, configs, starving, 700, aside),
            Ask::Seed(p, config, seed) => m.seed(by, now, CHAOS_POOLS[*p], config, seed),
            Ask::Report(holdings, sole) => m.reconcile(by, now, holdings, *sole),
            Ask::All(all) => m.exchange(by, now, all),
        };
        if let Some(both) = &mut self.redis {
            both.now = now;
            both.set_clock().await;
            let (s, k) = (both.store.clone(), &both.keys);
            let ms = Duration::from_millis(700);
            let redis = match ask {
                Ask::Arrive(p, config, w) => {
                    s.slot_order_arrive(k, by, CHAOS_POOLS[*p], config, w).await
                }
                Ask::Release(r) => s.slot_order_release(k, by, r).await,
                Ask::Leave(ids) => s.slot_order_leave(k, by, ids).await,
                Ask::Poll(configs, starving, aside) => {
                    let long = aside.iter();
                    let long = long.map(|(m, t)| (m.clone(), Duration::from_millis(*t)));
                    let long: Vec<_> = long.collect();
                    s.slot_order_poll(k, by, configs, starving, ms, &long).await
                }
                Ask::Seed(p, config, seed) => {
                    s.slot_order_seed(k, by, CHAOS_POOLS[*p], config, seed)
                        .await
                }
                Ask::Report(holdings, sole) => s.slot_order_reconcile(k, by, holdings, *sole).await,
                Ask::All(all) => s.slot_order_exchange(k, by, all).await,
            };
            let redis = redis.unwrap_or_else(|e| panic!("{ask:?}: {e}")).untimed();
            assert_eq!(format!("{answer:?}"), format!("{redis:?}"), "{ask:?}");
        }
        self.note(format!("   -> {answer:?}"));
        self.look(Some((by, ask)), &[&answer]);
        answer
    }

    /// Compare what is there with what was, after a call.
    fn look(&mut self, call: Option<(&OrderCaller, &Ask)>, answers: &[&OrderAnswer]) {
        self.model.take_pokes();
        let new = View::of(&self.model.dump(self.now));
        let old = std::mem::replace(&mut self.view, new);
        let new = &self.view;

        // The totals are what is held.
        let mut sum: BTreeMap<String, usize> = BTreeMap::new();
        let held = new.held.values().flatten().chain(&new.by_hold);
        for (field, n) in held {
            *sum.entry(field.clone()).or_default() += n;
        }
        if sum != new.totals {
            self.fail("the totals are not the sum of what is held");
        }
        let known = |name: &String| new.lines.contains_key(name);
        self.miscounted.retain(known);
        let reported = matches!(call, Some((_, Ask::Report(..))));
        let ended = call.map_or(&[][..], |(_, ask)| ask.ended());
        self.check_limits(&old, reported, ended);
        self.check_bills(&old, call, answers);
    }

    fn check_limits(&self, old: &View, reported: bool, ended: &[OrderRelease]) {
        let new = &self.view;
        if reported || !self.miscounted.is_empty() {
            return;
        }
        for pool in &CHAOS_POOLS {
            let field = format!("p|{pool}");
            let (was, is) = (old.total(&field), new.total(&field));
            if is <= was {
                continue;
            }
            let Some([cap, model_cap, floor, global_cap, _]) = new.limits.get(*pool).copied()
            else {
                if is_aside(&new.aside, pool) {
                    // The last who waited there have been served.
                    continue;
                }
                self.fail("slots without a pool");
            };
            if new.total("g") > global_cap && new.total("g") > old.total("g") {
                self.fail("over the global ceiling");
            }
            let other = sibling_of(pool);
            let (theirs, requests) = match &other {
                Some(other) => (
                    new.total(&format!("p|{other}")),
                    new.total(&format!("n|{other}")),
                ),
                None => (0, 0),
            };
            // One request bigger than the room may have an empty pool.
            let alone = requests_in(new, pool) == 1;
            let fits = if pool.starts_with("b:") {
                let own = new.total(&format!("n|{pool}"));
                // One bigger than the room may have the other pool to itself,
                // and be served in the same call after this one: what counts
                // is what ran there before it, without what ended first.
                let before = other.as_ref().map_or(0, |o| {
                    let ended = ended.iter().filter(|r| r.pool == *o).map(|r| r.slots);
                    let ran = old.total(&format!("p|{o}"));
                    ran.saturating_sub(ended.sum())
                });
                let theirs = match &other {
                    Some(o) if theirs != before && requests_in(new, o) == 1 => 0,
                    _ => theirs.min(before),
                };
                is <= cap.saturating_sub(theirs)
                    || (is <= floor && own + theirs <= model_cap)
                    || alone && theirs < model_cap.max(cap)
            } else {
                is + requests <= cap || alone && requests < cap
            };
            if !fits {
                self.fail(&format!("{pool} went from {was} to {is} slots of {cap}"));
            }
        }
        for p in &self.people {
            for pool in CHAOS_POOLS {
                for (kind, id, cap) in [("t", p.tenant, p.caps[0]), ("k", p.key, p.caps[1])] {
                    let field = format!("{kind}|{pool}|{id}");
                    let (was, is) = (old.total(&field), new.total(&field));
                    // Caps are fixed in this test.
                    if cap > 0 && is > was && is > cap {
                        self.fail(&format!("{field} runs {is} of {cap}"));
                    }
                }
            }
        }
    }

    /// Each standing has moved by what was charged, undone and settled, or up
    /// to where others stand.
    fn check_bills(
        &self,
        old: &View,
        call: Option<(&OrderCaller, &Ask)>,
        answers: &[&OrderAnswer],
    ) {
        let new = &self.view;
        let mut changes: Vec<(Bill, f64)> = Vec::new();
        let mut collected: BTreeSet<(String, u64)> = BTreeSet::new();
        if let Some((by, _)) = call {
            for reply in answers.iter().filter_map(|a| a.as_ref().ok()) {
                for grant in &reply.grants {
                    let at = (by.gateway.clone(), grant.id);
                    if !old.offers.contains_key(&at) {
                        changes.push((Bill::of(grant), grant.charged.cost));
                    }
                    collected.insert(at);
                }
            }
        }
        for (at, bill) in &new.offers {
            if !old.offers.contains_key(at) {
                changes.push((bill.clone(), bill.cost));
            }
        }
        for (at, bill) in &old.offers {
            if !new.offers.contains_key(at) && !collected.contains(at) {
                changes.push((bill.clone(), -bill.cost));
            }
        }
        let ended = match (call, answers.first()) {
            (Some((_, ask)), Some(Ok(_))) => ask.ended(),
            _ => &[],
        };
        // What time costs, which each that ends changes for the next.
        let mut prices: BTreeMap<&str, [f64; 2]> = BTreeMap::new();
        for r in ended {
            let grant = OrderGrant {
                id: 0,
                pool: r.pool.clone(),
                tenant: r.tenant,
                key: r.key,
                slots: r.slots,
                charged: r.charged.clone(),
            };
            let mut bill = Bill::of(&grant);
            let here = old.ledgers.get(&r.pool) == Some(&bill.ledger);
            match r.end {
                OrderEnd::Undo if here => {
                    let cost = -bill.cost;
                    changes.push((bill, cost));
                }
                OrderEnd::Settle { held_ms, cost } if held_ms > 0.0 && cost > 0.0 => {
                    let price = prices.entry(&r.pool).or_insert_with(|| {
                        let was = old.prices.get(&r.pool);
                        was.copied().unwrap_or_default()
                    });
                    let ran = held_ms * r.slots as f64;
                    *price = [price[0] * 0.995 + cost, price[1] * 0.995 + ran];
                    let due = ran * price[0] / price[1];
                    if here {
                        let more = due - bill.cost;
                        changes.push((bill, more));
                    } else {
                        // In full, to whoever they are now.
                        let t = old.tenants.get(&(r.pool.clone(), r.tenant));
                        let k = old.keys.get(&(r.pool.clone(), r.key));
                        if let Some(t) = t {
                            bill.tenant.1 = t.0;
                            bill.key.1 = k.filter(|k| k.1 == r.tenant).map_or(0, |k| k.0);
                            let p = self.people.iter().find(|p| p.key == r.key).unwrap();
                            bill.weights = [p.weights[1] as f64, p.weights[2] as f64];
                            changes.push((bill, due));
                        }
                    }
                }
                _ => {}
            }
        }
        for (pool, price) in &prices {
            if new.prices[*pool] != *price {
                self.fail(&format!("time in {pool} costs {:?}", new.prices[*pool]));
            }
        }

        let near = |a: f64, b: f64| (a - b).abs() <= 1e-6 * (1.0 + a.abs().max(b.abs()));
        let mut moved: BTreeMap<(bool, String, Uuid, u64), (f64, f64)> = BTreeMap::new();
        for (bill, by) in &changes {
            for (tenant, (id, seq), w) in [
                (true, bill.tenant, bill.weights[0]),
                (false, bill.key, bill.weights[1]),
            ] {
                let at = moved
                    .entry((tenant, bill.pool.clone(), id, seq))
                    .or_default();
                at.0 += by / w;
                at.1 += (by / w).abs();
            }
        }
        for ((pool, id), t) in &new.tenants {
            let Some(was) = old.tenants.get(&(pool.clone(), *id)) else {
                continue;
            };
            if was.0 != t.0 || old.ledgers.get(pool) != new.ledgers.get(pool) {
                continue;
            }
            let (by, size) = moved
                .get(&(true, pool.clone(), *id, t.0))
                .copied()
                .unwrap_or_default();
            let slack = 1e-6 * size;
            let due = was.2 + by;
            if near(t.2, due) || (t.2 - due).abs() <= slack {
                continue;
            }
            let others = new.tenants.iter().chain(&old.tenants);
            let others = others.filter(|((p, _), o)| {
                p == pool && (self.algorithm == W || o.1 == t.1 || o.1 == was.1)
            });
            let top = others.map(|(_, o)| o.2).fold(f64::MIN, f64::max);
            if t.2 < due || t.2 > top.max(due) + slack {
                self.fail(&format!(
                    "tenant {id} in {pool} stood at {} and was billed {by}, now at {}",
                    was.2, t.2
                ));
            }
        }
        for ((pool, id), k) in &new.keys {
            let Some(was) = old.keys.get(&(pool.clone(), *id)) else {
                continue;
            };
            if was.0 != k.0 || old.ledgers.get(pool) != new.ledgers.get(pool) {
                continue;
            }
            let (by, size) = moved
                .get(&(false, pool.clone(), *id, k.0))
                .copied()
                .unwrap_or_default();
            let due = was.2 + by;
            if k.2 < due && !near(k.2, due) && due - k.2 > 1e-6 * size {
                self.fail(&format!(
                    "key {id} in {pool} stood at {} and was billed {by}, now at {}",
                    was.2, k.2
                ));
            }
        }
    }

    /// What each gateway knows for sure is what is recorded for it.
    fn check_nodes(&self) {
        for node in self.nodes.iter().filter(|n| !n.doubt) {
            let Some(line) = self.view.lines.get(&node.name) else {
                continue;
            };
            let mut runs: BTreeMap<String, usize> = BTreeMap::new();
            for r in &node.running {
                let g = &r.grant;
                *runs.entry("g".into()).or_default() += 1;
                *runs.entry(format!("p|{}", g.pool)).or_default() += g.slots;
                *runs
                    .entry(format!("t|{}|{}", g.pool, g.tenant))
                    .or_default() += 1;
                *runs.entry(format!("k|{}|{}", g.pool, g.key)).or_default() += 1;
                if g.pool.starts_with("b:") {
                    *runs.entry(format!("n|{}", g.pool)).or_default() += 1;
                }
            }
            let held = self.view.held.get(&node.name).cloned().unwrap_or_default();
            if runs != held {
                self.fail(&format!("{} runs {runs:?} and holds {held:?}", node.name));
            }
            if *line != node.line {
                continue;
            }
            for (id, asked) in node.waiting.iter().filter(|(_, a)| a.line == node.line) {
                let place = (format!("{}|{line}", node.name), *id);
                let offer = (node.name.clone(), *id);
                if !self.view.waits.contains_key(&place) && !self.view.offers.contains_key(&offer) {
                    let pool = CHAOS_POOLS[asked.pool];
                    self.fail(&format!("{} {id} in {pool} is forgotten", node.name));
                }
            }
        }
    }

    fn by(&self, g: usize) -> OrderCaller {
        OrderCaller {
            gateway: self.nodes[g].name.clone(),
            algorithm: self.algorithm,
            epoch: self.nodes[g].epoch,
        }
    }

    fn fate(&mut self) -> Fate {
        if self.dice.roll(1_000) >= self.faults {
            return Fate::Fine;
        }
        self.dice.one(&[Fate::AnswerLost, Fate::Twice, Fate::Late])
    }

    /// Send a call of gateway `g`, and act on the answer if one comes.
    async fn send(&mut self, g: usize, ask: Ask) {
        let by = self.by(g);
        match self.fate() {
            Fate::Fine => {
                let answer = self.call(&by, &ask).await;
                self.after(g, &ask, answer).await;
                self.check_nodes();
            }
            Fate::AnswerLost => {
                self.saw("answer lost");
                drop(self.call(&by, &ask).await);
                self.nodes[g].doubt = true;
            }
            Fate::Twice => {
                self.saw("twice");
                self.miscounted.insert(by.gateway.clone());
                drop(self.call(&by, &ask).await);
                self.now += self.dice.roll(3);
                drop(self.call(&by, &ask).await);
                self.nodes[g].doubt = true;
            }
            Fate::Late => {
                self.saw("late");
                self.late.push((by, ask));
                self.nodes[g].doubt = true;
            }
        }
    }

    async fn after(&mut self, g: usize, ask: &Ask, answer: OrderAnswer) {
        let reply = match answer {
            Ok(reply) => reply,
            Err(OrderRefusal::NotLive) => {
                self.saw("not live");
                self.nodes[g].doubt = true;
                self.beat(&self.nodes[g].name.clone()).await;
                return;
            }
            Err(_) => {
                self.saw("start over");
                self.nodes[g].doubt = true;
                return;
            }
        };
        let now = self.now;
        let aside: Vec<String> = reply.aside.into_iter().map(|(name, _)| name).collect();
        if !aside.is_empty() {
            self.saw("aside");
        }
        let node = &mut self.nodes[g];
        for id in ask.arrived() {
            let asked = node.waiting.get_mut(&id).unwrap();
            if !is_aside(&aside, CHAOS_POOLS[asked.pool]) {
                asked.line = reply.line;
            }
        }
        // It takes up what was set aside, or has come back, with a report.
        node.doubt |= aside != node.aside;
        if let Ask::Report(..) = ask {
            node.aside = aside;
            node.doubt = false;
            self.miscounted.remove(&node.name);
        }
        if reply.line != node.line {
            node.line = reply.line;
            node.muted_until = now + reply.mute_ms;
        }
        for grant in reply.grants {
            let Some(asked) = node.waiting.remove(&grant.id) else {
                panic!("{} was given a slot for {}", node.name, grant.id);
            };
            self.served += 1;
            node.running.push(Running {
                grant,
                hold: asked.waiter.hold,
                arrived: asked.arrived,
            });
        }
    }

    async fn report(&mut self, g: usize) {
        self.nodes[g].epoch += 1;
        let mut pools: BTreeMap<String, PoolHoldings> = BTreeMap::new();
        for r in &self.nodes[g].running {
            let pool = pools.entry(r.grant.pool.clone()).or_default();
            pool.pool = r.grant.pool.clone();
            pool.in_flight += 1;
            pool.slots += r.grant.slots;
            for (list, id) in [
                (&mut pool.tenants, r.grant.tenant),
                (&mut pool.keys, r.grant.key),
            ] {
                match list.iter_mut().find(|(known, _)| *known == id) {
                    Some((_, n)) => *n += 1,
                    None => list.push((id, 1)),
                }
            }
        }
        self.saw("report");
        self.send(g, Ask::Report(pools.into_values().collect(), false))
            .await;
    }

    fn waiter(&mut self) -> OrderWaiter {
        self.last_id += 1;
        let p = self.dice.roll(self.people.len() as u64) as usize;
        let (person, d) = (&self.people[p], &mut self.dice);
        OrderWaiter {
            id: self.last_id,
            line: 0,
            age_ms: 0,
            cost: match d.roll(12) {
                0 => 1.0e-6,
                1 => 1.0e9,
                _ => 1.0 + d.roll(1 << 20) as f64 / 7.0,
            },
            slots: if d.percent(8) {
                1 + d.roll(4) as usize
            } else {
                1
            },
            group: format!("g{}", person.group),
            group_weight: person.weights[0],
            tenant: person.tenant,
            tenant_weight: person.weights[1],
            tenant_cap: person.caps[0],
            key: person.key,
            key_weight: person.weights[2],
            key_cap: person.caps[1],
            hold: d
                .percent(40)
                .then(|| format!("s|{}|{}", person.key.simple(), d.roll(2))),
        }
    }

    /// Requests that are in no line, up to a batch of one pool.
    async fn line_up(&mut self, g: usize) -> bool {
        let node = &self.nodes[g];
        if node.doubt || self.now < node.muted_until {
            return false;
        }
        let out = |a: &&Asked| a.line != node.line && !is_aside(&node.aside, CHAOS_POOLS[a.pool]);
        let Some(pool) = node.waiting.values().find(out).map(|a| a.pool) else {
            return false;
        };
        let waiters = self.out_of_line(g, pool, ORDER_BATCH);
        let config = self.configs[pool].clone();
        self.send(g, Ask::Arrive(pool, config, waiters)).await;
        true
    }

    /// Those of a pool that are in no line, at most `most`.
    fn out_of_line(&self, g: usize, pool: usize, most: usize) -> Vec<OrderWaiter> {
        let node = &self.nodes[g];
        node.waiting
            .values()
            .filter(|a| a.line != node.line && a.pool == pool)
            .take(most)
            .map(|a| {
                let mut w = a.waiter.clone();
                w.line = a.line;
                w.age_ms = self.now.saturating_sub(a.arrived);
                w
            })
            .collect()
    }

    /// What has ended, who has gone and who has come, all in one call.
    async fn all_at_once(&mut self, g: usize) {
        let mut all = OrderExchange::default();
        let strays = self.at_once > MOSTLY;
        for _ in 0..self.dice.roll(if strays { 15 } else { 5 }) {
            all.ended.extend(self.ending(g));
        }
        let muted = self.now < self.nodes[g].muted_until;
        if self.dice.percent(20) {
            let ids: Vec<u64> = self.nodes[g].waiting.keys().copied().collect();
            for _ in 0..(1 + self.dice.roll(3)).min(ids.len() as u64) {
                let id = self.dice.one(&ids);
                if self.nodes[g].waiting.remove(&id).is_some() {
                    all.gone.push(id);
                }
            }
        }
        if strays && self.dice.percent(50) {
            // Callers the order knows nothing of (any more): one never sent,
            // one whose request runs, one that has just been named.
            let runs = self.nodes[g].running.first().map(|r| r.grant.id);
            let named = all.gone.first().copied();
            let ids = [Some(self.last_id + 1_000_000), runs, named];
            for id in ids.into_iter().flatten() {
                let at = self.dice.roll(all.gone.len() as u64 + 1) as usize;
                all.gone.insert(at, id);
                self.saw("a stray");
            }
        }
        if !muted {
            let first = self.dice.roll(5) as usize;
            for i in 0..self.dice.roll(4) as usize {
                let pool = (first + i) % CHAOS_POOLS.len();
                if self.nodes[g].waiting.len() < 14 {
                    self.come(g, pool);
                }
                let waiters = self.out_of_line(g, pool, 6);
                if !waiters.is_empty() {
                    all.arrived.push(OrderArrivals {
                        pool: CHAOS_POOLS[pool].into(),
                        config: self.configs[pool].clone(),
                        waiters,
                    });
                }
            }
        }
        self.saw("all at once");
        self.send(g, Ask::All(all)).await;
    }

    /// One to three new requests for `pool`.
    fn come(&mut self, g: usize, pool: usize) {
        for _ in 0..1 + self.dice.roll(3) {
            let waiter = self.waiter();
            let asked = Asked {
                pool,
                arrived: self.now,
                line: 0,
                waiter,
            };
            self.nodes[g].waiting.insert(asked.waiter.id, asked);
        }
    }

    async fn arrive(&mut self, g: usize) {
        // So that a full pool has a line, not an endless one.
        if self.nodes[g].waiting.len() > 12 {
            return self.release(g).await;
        }
        let pool = self.dice.roll(5) as usize;
        self.come(g, pool);
        self.line_up(g).await;
    }

    async fn release(&mut self, g: usize) {
        if let Some(release) = self.ending(g) {
            self.send(g, Ask::Release(release)).await;
        }
    }

    /// One of those that run ends.
    fn ending(&mut self, g: usize) -> Option<OrderRelease> {
        let node = &mut self.nodes[g];
        if node.running.is_empty() {
            return None;
        }
        let d = &mut self.dice;
        let r = node
            .running
            .swap_remove(d.roll(node.running.len() as u64) as usize);
        let held_ms = match d.roll(10) {
            0 => 0.0,
            1 => 1.0e7,
            _ => 1.0 + d.roll(1 << 20) as f64 / 100.0,
        };
        let end = match d.roll(10) {
            0 => OrderEnd::Undo,
            1 => OrderEnd::Pardon { held_ms },
            _ => OrderEnd::Settle {
                held_ms,
                cost: r.grant.charged.cost,
            },
        };
        let ttl = Duration::from_millis(100 + d.roll(2_000));
        let hold = r.hold.filter(|_| d.percent(80)).map(|id| SlotHold {
            id,
            ttl,
            max_held: 1 + d.roll(4) as usize,
            arrived_ago: Duration::from_millis(self.now.saturating_sub(r.arrived)),
            remember: Duration::from_secs(60),
            max_run: 1 + d.roll(3) as u32,
        });
        Some(OrderRelease {
            pool: r.grant.pool,
            tenant: r.grant.tenant,
            key: r.grant.key,
            slots: r.grant.slots,
            charged: r.grant.charged,
            end,
            hold,
        })
    }

    async fn step(&mut self) {
        self.now += match self.dice.roll(300) {
            0 => 16_000,
            1..=8 => self.dice.roll(1_500),
            _ => self.dice.roll(25),
        };
        if self.faults > 0 && self.dice.roll(1_500) == 0 {
            self.saw("clock back");
            let by = self.dice.one(&[40, 900, 20_000, 3_600_000]);
            let by = self.dice.roll(by);
            self.now -= by;
            // Only the server's: a gateway counts what goes by.
            for node in &mut self.nodes {
                node.muted_until = node.muted_until.saturating_sub(by);
                let running = node.running.iter_mut().map(|r| &mut r.arrived);
                for arrived in node
                    .waiting
                    .values_mut()
                    .map(|a| &mut a.arrived)
                    .chain(running)
                {
                    *arrived -= by;
                }
            }
        }
        if self.faults > 0 && self.dice.roll(1_500) == 0 {
            self.saw("everything lost");
            self.model = ClusterOrder::default();
            for name in &self.listening {
                self.model.set_listening(name, true);
            }
            if let Some(both) = &self.redis {
                both.drop_keys().await;
            }
            self.view = View::default();
            self.miscounted.clear();
        }
        if !self.late.is_empty() && self.dice.percent(10) {
            let i = self.dice.roll(self.late.len() as u64) as usize;
            let (by, ask) = self.late.swap_remove(i);
            let node = self.nodes.iter().find(|n| n.name == by.gateway);
            let over = node.is_some_and(|n| n.epoch > by.epoch && !n.doubt)
                && self.view.lines.contains_key(&by.gateway);
            let before = self.model.dump(self.now);
            let answer = self.call(&by, &ask).await;
            if over {
                if answer.is_ok() {
                    self.fail("a call of an epoch that is over was carried out");
                }
                if before != self.model.dump(self.now) {
                    self.fail("a refused call changed something");
                }
                self.saw("late and refused");
            }
        }
        if self.nodes.is_empty() {
            self.join().await;
        }
        let g = self.dice.roll(self.nodes.len() as u64) as usize;
        if self.nodes[g].doubt {
            if self.dice.percent(50) {
                self.report(g).await;
            }
            return;
        }
        if self.at_once > 0 && self.dice.percent(self.at_once) {
            return self.all_at_once(g).await;
        }
        match self.dice.roll(1_000) {
            0..=329 => self.arrive(g).await,
            330..=669 => self.release(g).await,
            670..=799 => self.send(g, Ask::Poll(vec![], vec![], vec![])).await,
            800..=829 => {
                let pool = self.dice.one(&CHAOS_POOLS).to_string();
                self.send(g, Ask::Poll(vec![], vec![pool], vec![])).await;
            }
            830..=835 => {
                let name = match self.dice.roll(12) {
                    0 => ALL_ASIDE.to_string(),
                    _ => aside_name(self.dice.one(&CHAOS_POOLS)),
                };
                let long = self.dice.one(&[1, 200, 1_500, 5_000]);
                self.send(g, Ask::Poll(vec![], vec![], vec![(name, long)]))
                    .await;
            }
            836..=889 => drop(self.line_up(g).await),
            890..=939 => {
                let ids: Vec<u64> = self.nodes[g].waiting.keys().copied().collect();
                if ids.is_empty() {
                    return;
                }
                let id = self.dice.one(&ids);
                self.nodes[g].waiting.remove(&id);
                self.send(g, Ask::Leave(vec![id])).await;
            }
            940..=979 => self.beat(&self.nodes[g].name.clone()).await,
            980..=983 if self.nodes.len() < 5 => self.join().await,
            984..=987 if self.faults > 0 => {
                // It dies with all it has.
                self.saw("died");
                let node = self.nodes.swap_remove(g);
                self.model.set_listening(&node.name, false);
                self.listening.remove(&node.name);
            }
            988..=989 => {
                let p = self.dice.roll(5) as usize;
                let config = self.configs[p].clone();
                let seed = OrderSeed {
                    groups: vec![SeedGroup {
                        name: "g1".into(),
                        weight: 78,
                        lead: self.dice.cost(),
                    }],
                    ..OrderSeed::default()
                };
                self.send(g, Ask::Seed(p, config, seed)).await;
            }
            _ => {}
        }
    }

    /// Every gateway asks for what it is due, as often as a real one, until
    /// nothing changes any more. Nobody may then wait while there is room.
    async fn settle_down(&mut self) {
        let faults = std::mem::replace(&mut self.faults, 0);
        let mut calm = 0;
        for round in 0.. {
            if round > 200 {
                self.fail("it never comes to rest");
            }
            let served = self.served;
            let mut lined_up = false;
            self.now += 130;
            for g in 0..self.nodes.len() {
                for _ in 0..3 {
                    if self.nodes[g].doubt {
                        self.report(g).await;
                    }
                }
                while self.line_up(g).await {
                    lined_up = true;
                }
                let waits = self.nodes[g].waiting.values();
                lined_up |= waits.into_iter().any(|a| a.line != self.nodes[g].line);
                for more in 0.. {
                    if more > 400 {
                        self.fail("there is always more to do");
                    }
                    let by = self.by(g);
                    let ask = Ask::Poll(vec![], vec![], vec![]);
                    let answer = self.call(&by, &ask).await;
                    let again = matches!(&answer, Ok(reply) if reply.more);
                    self.after(g, &ask, answer).await;
                    self.check_nodes();
                    if !again {
                        break;
                    }
                }
            }
            // What is on offer to a dead gateway stays so until it runs out,
            // which takes as long as the clock went back.
            let known =
                |(gateway, _): &(String, u64)| self.nodes.iter().any(|n| n.name == *gateway);
            let offered = self.view.offers.keys().any(known);
            let quiet = served == self.served && !lined_up && !offered;
            calm = if quiet { calm + 1 } else { 0 };
            if calm == 2 {
                break;
            }
        }
        self.check_room();
        self.faults = faults;
    }

    /// Nobody waits who could run. Only pools where all want one slot are
    /// looked at: a bigger request holds the others up on purpose.
    fn check_room(&self) {
        let v = &self.view;
        let waiting = |pool: &str| v.waits.values().any(|w| w.0 == pool);
        let ceiling = |pool: &str| v.limits.get(pool).map_or(usize::MAX, |l| l[3]);
        let g = v.total("g");
        let interactive_at_ceiling = CHAOS_POOLS
            .iter()
            .any(|p| !p.starts_with("b:") && waiting(p) && g >= ceiling(p));
        for ((line, id), (pool, key, slots)) in &v.waits {
            if v.waits.values().any(|w| w.0 == *pool && w.2 > 1) || *slots > 1 {
                continue;
            }
            let person = self.people.iter().find(|p| p.key == *key).unwrap();
            let [t, k] = [("t", person.tenant), ("k", person.key)]
                .map(|(kind, id)| v.total(&format!("{kind}|{pool}|{id}")));
            let under = |n: usize, cap: usize| cap == 0 || n < cap;
            if !under(t, person.caps[0]) || !under(k, person.caps[1]) || g >= ceiling(pool) {
                continue;
            }
            let [cap, model_cap, floor, _, share] = v.limits[pool];
            let used = v.total(&format!("p|{pool}"));
            let other = sibling_of(pool);
            let room = match &other {
                None => used < cap,
                Some(b) if !pool.starts_with("b:") => {
                    let below_floor =
                        v.total(&format!("p|{b}")) < v.limits.get(b).map_or(0, |l| l[2]);
                    let kept = v.total(&format!("n|{b}")) + usize::from(waiting(b) && below_floor);
                    used + kept < cap
                }
                Some(m) => {
                    let theirs = v.total(&format!("p|{m}"));
                    let own = v.total(&format!("n|{pool}"));
                    used < floor && own + theirs < model_cap
                        || !waiting(m)
                            && !interactive_at_ceiling
                            && used + theirs < cap
                            && g < share
                }
            };
            if room {
                self.fail(&format!("{line} {id} waits in {pool}, which has room"));
            }
        }
    }

    /// All that waits is served and ends, and nothing is left.
    async fn drain(&mut self) {
        self.faults = 0;
        self.late.clear();
        // Past every time that was noted before the clock went back.
        self.now += 40_000_000;
        for g in 0..self.nodes.len() {
            self.beat(&self.nodes[g].name.clone()).await;
        }
        for round in 0.. {
            self.settle_down().await;
            if self
                .nodes
                .iter()
                .all(|n| n.waiting.is_empty() && n.running.is_empty())
            {
                break;
            }
            if round > 2_000 {
                self.fail("somebody is never served");
            }
            for g in 0..self.nodes.len() {
                let n = self.nodes[g].running.len();
                for _ in 0..n {
                    self.release(g).await;
                }
                self.beat(&self.nodes[g].name.clone()).await;
            }
        }
        self.now += 5_000;
        for _ in 0..3 {
            for g in 0..self.nodes.len() {
                self.beat(&self.nodes[g].name.clone()).await;
            }
        }
        let left = self.model.dump(self.now);
        let kept = [
            "shared", "price", "replica", "ordering", "line", "recent", "chain",
        ];
        let kept = |line: &&String| !kept.iter().any(|word| line.starts_with(word));
        if left.iter().any(|line| kept(&line)) && !self.nodes.is_empty() {
            self.fail("something is left");
        }
    }
}

fn is_aside(aside: &[String], pool: &str) -> bool {
    aside
        .iter()
        .any(|a| a == ALL_ASIDE || *a == aside_name(pool))
}

fn requests_in(view: &View, pool: &str) -> usize {
    let of = format!("t|{pool}|");
    let running = view.totals.iter().filter(|(f, _)| f.starts_with(&of));
    running.map(|(_, n)| n).sum()
}

fn sibling_of(pool: &str) -> Option<String> {
    let (kind, model) = pool.split_once(':')?;
    Some(format!("{}:{model}", if kind == "m" { "b" } else { "m" }))
}

/// One history: calls and faults, now and then a look whether anyone waits
/// for nothing, and in the end everything drains.
async fn history(
    seed: u64,
    calls: u64,
    faults: u64,
    at_once: u64,
    store: Option<RedisStore>,
) -> BTreeMap<&'static str, usize> {
    let mut chaos = Chaos::new(seed, store, faults, at_once).await;
    for call in 0..calls {
        chaos.step().await;
        if call % 60 == 59 {
            chaos.settle_down().await;
        }
        if call % 50 == 49 {
            if let Some(both) = &chaos.redis {
                chaos.compare(both).await;
            }
        }
    }
    chaos.drain().await;
    if let Some(both) = &chaos.redis {
        chaos.compare(both).await;
        both.drop_keys().await;
    }
    *chaos.seen.entry("served").or_default() += chaos.served;
    *chaos.seen.entry("calls").or_default() += chaos.calls;
    chaos.seen
}

impl Chaos {
    async fn compare(&self, both: &Both) {
        let redis = both.dumped(self.algorithm).await;
        // As of the last call.
        let model = self.model.dump(both.now);
        let only = |a: &BTreeSet<String>, b: &BTreeSet<String>| {
            a.difference(b).cloned().collect::<Vec<_>>().join("\n  ")
        };
        if model != redis {
            for line in &self.log {
                eprintln!("{line}");
            }
            panic!(
                "only in the model:\n  {}\nonly in Redis:\n  {}",
                only(&model, &redis),
                only(&redis, &model)
            );
        }
    }
}

/// With what gateways have to say call by call, then with half of it at once,
/// then with most of it, and strays among it. Those with a Redis beside are a quarter as many.
async fn histories(calls: u64, faults: u64, redis: bool) {
    let first = size("CHAOS_FIRST_SEED", 0);
    for (at_once, seeds) in [(0, 24), (MOSTLY, 8), (80, 8)] {
        let seeds = size("CHAOS_SEEDS", seeds) / if redis { 4 } else { 1 };
        some_histories(first..first + seeds, calls, faults, at_once, redis).await;
    }
}

async fn some_histories(
    seeds: std::ops::Range<u64>,
    calls: u64,
    faults: u64,
    at_once: u64,
    redis: bool,
) {
    let mut tasks = futures_util::stream::iter(seeds)
        .map(|seed| async move {
            let run = tokio::spawn(async move {
                let store = if redis { test_store().await } else { None };
                history(seed, calls, faults, at_once, store).await
            });
            (seed, run.await)
        })
        .buffer_unordered(size("CHAOS_AT_ONCE", 3) as usize);
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    while let Some((seed, done)) = tasks.next().await {
        for (what, n) in done.unwrap_or_else(|_| panic!("seed {seed} failed")) {
            *seen.entry(what).or_default() += n;
        }
    }
    println!("{seen:?}");
}

/// No faults, so nothing is excused by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn nobody_waits_beside_a_free_slot() {
    histories(600, 0, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_books_balance_over_a_network_that_fails() {
    histories(600, 40, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn redis_does_the_same_over_a_network_that_fails() {
    if test_store().await.is_none() {
        return;
    }
    histories(600, 40, true).await;
}
