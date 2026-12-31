//! Whole schedulers on several gateways, under load, over a network that
//! brings calls and answers in any order, loses some and applies others long
//! after they were given up. Gateways come and go, one without the order
//! joins and leaves, the backend fails and loses what it knew, callers give
//! up at any moment. Time is tokio's and goes by at once, so a run of
//! seconds takes milliseconds.
//!
//! Whatever happens: every request is served once or its caller gave up, no
//! limit is passed while all gateways follow the shared counts, a bill is
//! settled once, and when all have gone nothing is left anywhere.
//!
//! `OBLETH_TEST_STORM_SEEDS` runs more of them, `OBLETH_TEST_STORM_FIRST_SEED`
//! starts elsewhere. A seed gives the same load and faults, but not the same
//! run: the scheduler rolls dice of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

use super::*;
use crate::cluster::{OrderAnswer, OrderRefusal, OrderUsage, ALL_ASIDE};
use crate::shared::{InMemorySlots, OrderBy, OrderCall, OrderFuture};
use crate::view::PeerViews;

#[derive(Clone)]
struct Dice(Arc<Mutex<u64>>);

impl Dice {
    fn new(seed: u64) -> Self {
        let mut dice = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d;
        dice = (dice ^ (dice >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        Dice(Arc::new(Mutex::new(dice)))
    }

    fn roll(&self, sides: u64) -> u64 {
        let mut state = self.0.lock().unwrap();
        let next = state.wrapping_mul(6_364_136_223_846_793_005);
        *state = next.wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) % sides.max(1)
    }

    fn percent(&self, n: u64) -> bool {
        self.roll(100) < n
    }

    fn ms(&self, below: u64) -> Duration {
        Duration::from_millis(self.roll(below))
    }
}

/// What one run is made of.
#[derive(Debug, Clone)]
struct Plan {
    algorithm: FairshareAlgorithm,
    gateways: usize,
    caps: [usize; 2],
    ceiling: usize,
    /// The longest way, one way, in ms.
    trip: u64,
    /// Calls of the order that go wrong, of a thousand.
    faults: u64,
    /// Callers who give up before long, in percent.
    leave: u64,
    /// Tenants and keys have limits of their own.
    capped: bool,
    sessions: bool,
    background: bool,
    /// A gateway without the order comes and goes.
    mixed: bool,
    /// Gateways lose their heartbeat, the backend fails or forgets.
    wild: bool,
    /// How often counts are put right: what runs is reported every 12 times.
    reconcile: Duration,
    callers: usize,
    load: Duration,
    /// The way of the last gateway is that much longer, in ms.
    far: u64,
    /// The backend does one call at a time, and each request it names takes so
    /// many µs, as on Redis.
    busy: u64,
    /// Requests end together, at the next multiple of so many ms.
    grid: u64,
    /// The room on the models' servers changes all the time, so background
    /// requests step back from the line and return.
    rooms: bool,
    /// Now and then a model is set aside, or all are, and come back.
    asides: bool,
}

impl Plan {
    fn new(dice: &Dice) -> Self {
        use FairshareAlgorithm::{Hierarchical, Weighted};
        let [cap, other] = [1 + dice.roll(12) as usize, 1 + dice.roll(5) as usize];
        Plan {
            algorithm: [Hierarchical, Weighted][dice.roll(2) as usize],
            gateways: 2 + dice.roll(3) as usize,
            caps: [cap, other],
            ceiling: if dice.percent(30) {
                1 + dice.roll((cap + other) as u64) as usize
            } else {
                1_000
            },
            trip: [1, 3, 10, 40][dice.roll(4) as usize],
            faults: [0, 0, 5, 30][dice.roll(4) as usize],
            leave: [0, 10, 40][dice.roll(3) as usize],
            capped: dice.percent(40),
            sessions: dice.percent(30),
            background: dice.percent(40),
            mixed: dice.percent(25),
            wild: dice.percent(30),
            reconcile: Duration::from_millis([40, 500][dice.roll(2) as usize]),
            callers: 5 + dice.roll(50) as usize,
            load: Duration::from_secs(4 + dice.roll(10)),
            far: 0,
            busy: 0,
            grid: 0,
            rooms: false,
            asides: false,
        }
    }

    /// With dice of its own, so that a seed keeps the load it had without.
    fn strained(mut self, seed: u64) -> Self {
        let dice = Dice::new(!seed);
        self.far = [0, 0, 0, 25, 90][dice.roll(5) as usize];
        self.busy = [0, 0, 300, 1_000, 3_000][dice.roll(5) as usize];
        self.grid = [0, 0, 20, 60][dice.roll(4) as usize];
        self.rooms = self.background && dice.percent(50);
        self.asides = dice.percent(50);
        if self.rooms && self.is_clean() {
            // No report puts right what gets lost on the way.
            self.reconcile = Duration::from_secs(600);
        }
        self
    }

    /// Background work beside other work, over a way long enough for calls to
    /// overtake each other, on servers whose room changes.
    fn with_rooms(mut self) -> Self {
        (self.background, self.rooms) = (true, true);
        (self.faults, self.mixed, self.wild) = (0, false, false);
        (self.trip, self.callers) = (self.trip.max(10), self.callers.max(20));
        self.reconcile = Duration::from_secs(600);
        self.asides = false;
        self
    }

    /// Nothing goes wrong and nothing changes.
    fn is_clean(&self) -> bool {
        self.faults == 0 && !self.mixed && !self.wild
    }
}

/// What the callers see, and what the backend was told.
#[derive(Default)]
struct Books {
    held: HashMap<String, usize>,
    /// Since when each request waits, by pool.
    waiting: HashMap<String, BTreeSet<(Instant, u32)>>,
    /// Since when a pool has had room that somebody waits for.
    idle_since: HashMap<String, Instant>,
    /// Until then some gateway may have gone by itself.
    rough_until: Option<Instant>,
    served: Vec<u32>,
    gave_up: usize,
    /// Bills settled in the cluster, by their estimate, which is unique.
    settled: HashMap<u64, usize>,
    problems: Vec<String>,
    log: Vec<String>,
    seen: BTreeMap<&'static str, usize>,
}

impl Books {
    fn rough(&self) -> bool {
        self.rough_until.is_some_and(|t| t > Instant::now())
    }
    fn rough_for(&mut self, time: Duration) {
        self.rough_until = self.rough_until.max(Some(Instant::now() + time));
    }
    fn saw(&mut self, what: &'static str) {
        *self.seen.entry(what).or_default() += 1;
    }
}

type Shared<T> = Arc<Mutex<T>>;

#[derive(Clone)]
struct World {
    began: Instant,
    plan: Arc<Plan>,
    dice: Dice,
    books: Shared<Books>,
    cluster: InMemoryCluster,
    gateways: Vec<FairShare>,
    /// Which gateways have a heartbeat, and which the backend has forgotten.
    alive: Shared<Vec<bool>>,
    forgotten: Shared<Vec<bool>>,
    /// Faults still happen.
    faulty: Arc<AtomicBool>,
    cost: Arc<std::sync::atomic::AtomicU32>,
    /// When the backend is done with what has come so far.
    free_at: Shared<Option<Instant>>,
}

fn name(gateway: usize) -> String {
    format!("gw-{gateway}")
}

/// One gateway's way to the backend.
struct Wire {
    world: World,
    name: String,
    slots: InMemorySlots,
    /// The longest way, one way, in ms.
    trip: u64,
}

impl Wire {
    /// The backend's turn for a call that names so many requests.
    async fn turn(world: World, named: u64) {
        if world.plan.busy == 0 {
            return;
        }
        let done = {
            let mut free = world.free_at.lock().unwrap();
            let begins = free.unwrap_or(world.began).max(Instant::now());
            let done = begins + Duration::from_micros(world.plan.busy * (1 + named) / 2);
            *free = Some(done);
            done
        };
        tokio::time::sleep_until(done).await;
    }

    fn slow<T: Send + 'static, E: Send + 'static>(
        &self,
        ask: impl FnOnce(
                &InMemorySlots,
            )
                -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, E>> + Send>>
            + Send
            + 'static,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, E>> + Send>> {
        let (slots, trip) = (self.slots.clone(), self.trip + 1);
        let (there, back) = (self.world.dice.ms(trip), self.world.dice.ms(trip));
        let world = self.world.clone();
        Box::pin(async move {
            tokio::time::sleep(there).await;
            Wire::turn(world, 0).await;
            let answer = ask(&slots).await;
            tokio::time::sleep(back).await;
            answer
        })
    }
}

impl SharedSlots for Wire {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)> {
        self.slow(|s| s.acquire(claim))
    }
    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts> {
        self.slow(|s| s.release(slot))
    }
    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)> {
        self.slow(|s| s.hold(slot, hold))
    }
    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome> {
        self.slow(|s| s.reconcile(holdings))
    }
    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)> {
        self.slow(|s| s.totals(pools))
    }
    fn publish_view(&self, view: ReplicaView, ttl: Duration) -> SlotFuture<()> {
        self.slow(move |s| s.publish_view(view, ttl))
    }
    fn peer_views(&self) -> SlotFuture<PeerViews> {
        self.slow(|s| s.peer_views())
    }
    fn order_usage(
        &self,
        algorithm: FairshareAlgorithm,
        pool: String,
        tenants: Vec<Uuid>,
        keys: Vec<Uuid>,
    ) -> OrderFuture<OrderUsage> {
        self.slow(move |s| s.order_usage(algorithm, pool, tenants, keys))
    }

    fn order(&self, by: OrderBy, call: OrderCall) -> OrderFuture<OrderAnswer> {
        let (world, slots) = (self.world.clone(), self.slots.clone());
        let (dice, trip) = (&world.dice, self.trip + 1);
        let (there, back) = (dice.ms(trip), dice.ms(trip));
        let named = call.ended().len() + call.arrived().len() + call.gone().len();
        let faulty = world.faulty.load(Ordering::Relaxed);
        let fault = (faulty && dice.roll(1_000) < world.plan.faults).then(|| dice.roll(6));
        let late = Duration::from_millis(900) + dice.ms(1_500);
        let failed = |text: &str| Err(OrderError::Backend(text.into()));
        let bills = call.ended().iter().filter_map(|r| match r.end {
            OrderEnd::Settle { cost, .. } => Some(cost as u64),
            OrderEnd::Pardon { .. } | OrderEnd::Undo => None,
        });
        let bills: Vec<u64> = bills.collect();
        let books = world.books.clone();
        let sender = self.name.clone();
        let logs = world.clone();
        if size("STORM_TRACE", 0) == 1 {
            let mut told = format!("{call:?}");
            told.truncate(400);
            world.log(format!("{sender} asks {} fault {fault:?} {told}", by.epoch));
        }
        let apply = move || async move {
            let answer = slots.order(by, call).await;
            if size("STORM_TRACE", 0) == 1 {
                let told = match &answer {
                    Ok(Ok(r)) => format!(
                        "line {} more {} global {} grants {:?} pools {:?}",
                        r.line,
                        r.more,
                        r.global,
                        r.grants
                            .iter()
                            .map(|g| (g.id, &g.pool, g.tenant.as_u128() as u8))
                            .collect::<Vec<_>>(),
                        r.pools
                            .iter()
                            .map(|p| (&p.pool, p.slots, p.waiting))
                            .collect::<Vec<_>>(),
                    ),
                    other => format!("{other:?}"),
                };
                logs.log(format!("   {sender} at {} is told {told}", by.epoch));
            }
            let mut books = books.lock().unwrap();
            if let Ok(Ok(_)) = &answer {
                for bill in bills {
                    *books.settled.entry(bill).or_default() += 1;
                }
            }
            if let Ok(Err(refusal)) = &answer {
                books.saw(match refusal {
                    OrderRefusal::NotLive => "not live",
                    OrderRefusal::OldGateway => "old gateway",
                    OrderRefusal::StartOver => "start over",
                });
            }
            answer
        };
        Box::pin(async move {
            tokio::time::sleep(there).await;
            Wire::turn(world, named as u64).await;
            match fault {
                None => {
                    let answer = apply().await;
                    tokio::time::sleep(back).await;
                    answer
                }
                // Applied, and said to have failed.
                Some(0) => {
                    let _ = apply().await;
                    tokio::time::sleep(back).await;
                    failed("connection reset")
                }
                // Applied and never answered.
                Some(1) => {
                    let _ = apply().await;
                    std::future::pending().await
                }
                // Applied long after it was given up.
                Some(2) => {
                    tokio::spawn(async move {
                        tokio::time::sleep(late).await;
                        let _ = apply().await;
                    });
                    failed("timed out")
                }
                // Applied at once and answered about when it is given up.
                Some(3) => {
                    let answer = apply().await;
                    tokio::time::sleep(late).await;
                    answer
                }
                Some(4) => std::future::pending().await,
                // A fault of the script, which changes nothing.
                _ => {
                    tokio::time::sleep(back).await;
                    Err(OrderError::Script("attempt to index a nil value".into()))
                }
            }
        })
    }
}

/// Whom a request is from, and what it may use.
#[derive(Clone)]
struct Person {
    group: String,
    group_weight: i64,
    tenant: Uuid,
    weight: i64,
    tenant_cap: usize,
    key: Uuid,
    key_weight: i64,
    key_cap: usize,
}

impl World {
    fn start(seed: u64, change: fn(Plan) -> Plan) -> World {
        let dice = Dice::new(seed);
        let plan = change(Plan::new(&dice).strained(seed));
        World::of(dice, plan)
    }

    fn of(dice: Dice, plan: Plan) -> World {
        let n = plan.gateways;
        let world = World {
            began: Instant::now(),
            dice,
            books: Shared::default(),
            cluster: InMemoryCluster::new(),
            gateways: Vec::new(),
            alive: Arc::new(Mutex::new(vec![true; n])),
            forgotten: Arc::new(Mutex::new(vec![false; n])),
            faulty: Arc::new(AtomicBool::new(true)),
            cost: Arc::new(1_000.into()),
            free_at: Shared::default(),
            plan: Arc::new(plan),
        };
        let gateways = (0..n).map(|g| world.gateway(g)).collect();
        World { gateways, ..world }
    }

    fn gateway(&self, g: usize) -> FairShare {
        let plan = &self.plan;
        let capacity = Arc::new(StaticCapacity::new(plan.ceiling));
        let fs = FairShare::start(capacity, plan.algorithm, 32);
        let config = SharedSlotsConfig {
            shared_order: true,
            reconcile_interval: plan.reconcile,
            recovery_interval: Duration::from_millis(200),
            order_rest: Duration::from_millis(1_500),
            ..SharedSlotsConfig::default()
        };
        if plan.sessions {
            fs.set_session_affinity(Some(SessionAffinityConfig {
                hold: Duration::from_millis(200),
                ..SessionAffinityConfig::default()
            }));
        }
        let wire = Wire {
            world: self.clone(),
            name: name(g),
            slots: self.cluster.gateway(&name(g)),
            trip: plan.trip + if g + 1 == plan.gateways { plan.far } else { 0 },
        };
        fs.enable_shared_slots(Arc::new(wire), config);
        self.cluster.subscribe(&fs);
        let (poked, dice, lost) = (fs.clone(), self.dice.clone(), plan.faults);
        fs.set_poke_listening(true);
        self.cluster
            .join_order_with(&name(g), plan.algorithm, move |turn| {
                if dice.roll(1_000) >= lost {
                    let (poked, late) = (poked.clone(), dice.ms(8));
                    tokio::spawn(async move {
                        tokio::time::sleep(late).await;
                        poked.poke_for(Some(turn));
                    });
                }
            });
        fs
    }

    fn log(&self, what: String) {
        let at = self.began.elapsed().as_millis();
        self.books.lock().unwrap().log.push(format!("{at}: {what}"));
    }

    fn problem(&self, what: String) {
        self.log(format!("PROBLEM {what}"));
        self.books.lock().unwrap().problems.push(what);
    }

    /// As the gateway's heartbeat does it (`replicas.rs` of obleth-proxy).
    async fn beats(self, g: usize) {
        let fs = self.gateways[g].clone();
        let stats = fs.stats();
        loop {
            let part = stats.order.takes_part.load(Ordering::Relaxed);
            if self.alive.lock().unwrap()[g] {
                tokio::time::sleep(self.dice.ms(self.plan.trip + 1)).await;
                let lapsed = std::mem::take(&mut self.forgotten.lock().unwrap()[g]);
                if part {
                    self.cluster.revive(&name(g));
                } else {
                    self.cluster.step_out(&name(g));
                }
                let (live, ordered) = self.cluster.with_order(|o| o.fleet(unix_ms()));
                tokio::time::sleep(self.dice.ms(self.plan.trip + 1)).await;
                if lapsed {
                    fs.report_again();
                }
                fs.set_fleet(live, ordered && part);
            }
            let on = stats.order.on.load(Ordering::Relaxed);
            let pause = 300 + self.dice.roll(if on { 400 } else { 100 });
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(pause)) => {}
                _ = stats.order.changed.notified() => {}
            }
        }
    }

    /// A gateway that has given the backend up goes by its part of the limits.
    fn note_rough(&self) {
        let alone = |fs: &FairShare| fs.stats.mode() != SlotMode::Shared;
        if self.gateways.iter().any(alone) {
            let mut books = self.books.lock().unwrap();
            books.rough_for(Duration::from_secs(3));
            books.saw("by itself");
        }
    }

    /// Watch from outside that nobody stands beside a free slot.
    async fn watch(self) {
        let simple = !self.plan.capped && !self.plan.sessions && !self.plan.background;
        // Into the order lead a report, what is known of who is ahead and only
        // then the arrivals, each a call of its own, and the first waits for
        // the claims that are under way.
        let moving = 4 * 2 * (self.plan.trip + self.plan.far);
        let decided = |fs: &FairShare| {
            let order = &fs.stats.order;
            (order.on.load(Ordering::Relaxed), order.models_aside())
        };
        let (mut on, mut moved) = (Vec::new(), None::<Instant>);
        let longest = match (self.plan.faults, self.plan.mixed || self.plan.wild) {
            // Those on claims, after they left the order, ask for one slot at a
            // time once one was refused: over a long way that takes long.
            (0, false) => size("STORM_IDLE", 400) + 4 * 2 * self.plan.far,
            // A call is given up after a second, a gateway that let offers
            // lapse waits up to four, and an order that failed is left.
            _ => 9_000,
        };
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let now = Instant::now();
            self.note_rough();
            let on_now: Vec<(bool, Vec<String>)> = self.gateways.iter().map(decided).collect();
            if on != on_now {
                (on, moved) = (on_now, Some(now));
            }
            let moves = moved.is_some_and(|t| now - t < Duration::from_secs(1));
            let longest = longest + if moves { moving } else { 0 };
            let mut books = self.books.lock().unwrap();
            for (model, cap) in ["a", "b"].iter().zip(self.plan.caps) {
                let pool = PoolKey::Model(model.to_string()).slot_id();
                let count = |of: &HashMap<String, usize>, what: &str| *of.get(what).unwrap_or(&0);
                // Nor counted for one whose release or grant is on the way.
                let (here, all) = self
                    .cluster
                    .with_order(|o| (o.counts.total(&format!("p|{pool}")), o.counts.total("g")));
                let room = count(&books.held, &pool).max(here) < cap
                    && count(&books.held, "all").max(all) < self.plan.ceiling;
                let first = books.waiting.get(&pool).and_then(|w| w.first().copied());
                let Some((first, _)) = first.filter(|_| simple && room) else {
                    books.idle_since.remove(&pool);
                    continue;
                };
                let since = *books.idle_since.entry(pool.clone()).or_insert(now);
                let since = since.max(first);
                if now - since > Duration::from_millis(longest) {
                    books.idle_since.insert(pool.clone(), now);
                    drop(books);
                    self.problem(format!("{pool}: somebody waits beside a free slot"));
                    break;
                }
            }
        }
    }

    /// What goes wrong beside single calls.
    async fn events(self) {
        let plan = self.plan.clone();
        if !plan.mixed && !plan.wild {
            return;
        }
        loop {
            tokio::time::sleep(Duration::from_millis(200) + self.dice.ms(2_000)).await;
            let wild = plan.wild && (!plan.mixed || self.dice.percent(70));
            let pause = Duration::from_millis(50) + self.dice.ms(1_500);
            if !wild {
                self.log("a gateway without the order comes".into());
                self.cluster
                    .with_order(|o| o.old_heartbeat("old", unix_ms(), 60_000));
                // Longer than the time between two calls of the others: one
                // that nobody sees may leave the order's own counts wrong,
                // and a real one is live for its heartbeat's 15 s.
                tokio::time::sleep(Duration::from_millis(800) + pause).await;
                self.cluster.with_order(|o| o.old_farewell("old"));
                self.log("and is gone".into());
                continue;
            }
            self.books.lock().unwrap().rough_for(Duration::from_secs(4));
            let g = self.dice.roll(plan.gateways as u64) as usize;
            match self.dice.roll(5) {
                0 => {
                    self.log("the backend fails".into());
                    self.cluster.set_failing(true);
                    tokio::time::sleep(pause).await;
                    self.cluster.set_failing(false);
                }
                1 => {
                    self.log("the backend has forgotten everything".into());
                    self.cluster.with_order(|o| {
                        *o = ClusterOrder::default();
                        (0..plan.gateways).for_each(|g| o.set_listening(&name(g), true));
                    });
                    self.forgotten.lock().unwrap().fill(true);
                }
                2 | 3 => {
                    self.log(format!("{} has no heartbeat", name(g)));
                    self.kill(g);
                    tokio::time::sleep(pause).await;
                    self.alive.lock().unwrap()[g] = true;
                }
                _ => {
                    self.log(format!("only {} has one", name(g)));
                    for other in (0..plan.gateways).filter(|other| *other != g) {
                        self.kill(other);
                    }
                    tokio::time::sleep(pause).await;
                    self.alive.lock().unwrap().fill(true);
                }
            }
            // From when it is over.
            self.books.lock().unwrap().rough_for(Duration::from_secs(4));
        }
    }

    /// Models are set aside, for less time than it takes to hear of it or for
    /// longer, and some again before they are back.
    async fn set_asides(self, until: Instant) {
        while Instant::now() < until {
            tokio::time::sleep(self.dice.ms(1_500)).await;
            let name = ["m:a", "m:a", "m:b", ALL_ASIDE][self.dice.roll(4) as usize];
            let long = [10, 300, 3_000][self.dice.roll(3) as usize];
            let long = self.dice.ms(long).as_millis() as u64;
            self.log(format!("{name} is set aside for {long} ms"));
            self.cluster
                .with_order(|o| o.put_aside(name, unix_ms() + long));
            self.books.lock().unwrap().saw("set aside");
        }
    }

    /// Each gateway reads the servers' room for itself, now and then.
    async fn read_rooms(self, until: Instant) {
        while Instant::now() < until {
            tokio::time::sleep(self.dice.ms(150)).await;
            let load = |cap: usize| ServerLoad {
                room: self.dice.roll(2) as usize * self.dice.roll(2 * cap as u64 + 1) as usize,
                queueing: self.dice.percent(30),
            };
            let rooms = ["a", "b"].iter().zip(self.plan.caps);
            let rooms = rooms.map(|(model, cap)| (model.to_string(), load(cap)));
            let g = self.dice.roll(self.plan.gateways as u64) as usize;
            self.gateways[g].set_server_room(rooms.collect(), Duration::from_secs(60));
        }
        for fs in &self.gateways {
            fs.set_server_room(HashMap::new(), Duration::from_secs(60));
        }
    }

    fn kill(&self, g: usize) {
        self.alive.lock().unwrap()[g] = false;
        self.forgotten.lock().unwrap()[g] = true;
        self.cluster.kill(&name(g));
    }

    fn people(&self) -> Vec<Person> {
        let dice = &self.dice;
        let some = |sides: u64| 1 + dice.roll(sides) as i64;
        let id = |kind: u64, n: u64| Uuid::from_u64_pair(kind, n + 1);
        let limit = |sides: u64| match self.plan.capped && dice.percent(50) {
            true => 1 + dice.roll(sides) as usize,
            false => 0,
        };
        let groups: Vec<i64> = (0..3).map(|_| some(9)).collect();
        let tenants = 1 + dice.roll(6);
        let mut people = Vec::new();
        for t in 0..tenants {
            let group = dice.roll(3) as usize;
            let (weight, tenant_cap) = (some(5), limit(4));
            for k in 0..1 + dice.roll(4) {
                people.push(Person {
                    group: format!("g{group}"),
                    group_weight: groups[group],
                    tenant: id(1, t),
                    weight,
                    tenant_cap,
                    key: id(2, t * 10 + k),
                    key_weight: some(3),
                    key_cap: limit(3),
                });
            }
        }
        people
    }

    /// Somebody who sends one request after another.
    async fn caller(self, person: Person, until: Instant) {
        let dice = self.dice.clone();
        let session =
            (self.plan.sessions && dice.percent(60)).then(|| format!("s{}", dice.roll(99)));
        let background = self.plan.background && dice.percent(40);
        let home = dice.roll(self.plan.gateways as u64) as usize;
        let roams = dice.percent(20);
        while Instant::now() < until {
            if dice.percent(30) {
                tokio::time::sleep(dice.ms(200)).await;
            }
            let g = match roams {
                true => dice.roll(self.plan.gateways as u64) as usize,
                false => home,
            };
            let model = usize::from(dice.percent(25));
            let slots = match background && dice.percent(30) {
                true => 1 + dice.roll(3) as usize,
                false => 1,
            };
            self.request(&person, g, model, background, slots, session.as_deref())
                .await;
        }
    }

    async fn request(
        &self,
        person: &Person,
        g: usize,
        model: usize,
        background: bool,
        slots: usize,
        session: Option<&str>,
    ) {
        let dice = &self.dice;
        let model_name = ["a", "b"][model].to_string();
        let whole = PoolKey::Model(model_name.clone()).slot_id();
        let pool = match background {
            true => PoolKey::Background(model_name.clone()),
            false => PoolKey::Model(model_name.clone()),
        };
        let cost = self.cost.fetch_add(1, Ordering::Relaxed);
        let mut request = AdmitRequest::new(person.tenant, model_name, cost)
            .weight(person.weight)
            .key(person.key, person.key_weight)
            .group(person.group.clone(), person.group_weight)
            .model_cap(self.plan.caps[model])
            .slots(slots);
        if person.tenant_cap > 0 {
            request = request.tenant_cap(person.tenant_cap);
        }
        if person.key_cap > 0 {
            request = request.key_cap(person.key_cap);
        }
        if let Some(session) = session {
            request = request.session(session);
        }
        let gives_up = dice.percent(self.plan.leave);
        let patience = match gives_up {
            true => dice.ms(300),
            false => Duration::from_secs(60),
        };
        let asked = Instant::now();
        let waiting = |books: &mut Books| {
            let waiting = books.waiting.entry(whole.clone()).or_default();
            if !waiting.remove(&(asked, cost)) {
                waiting.insert((asked, cost));
            }
        };
        waiting(&mut self.books.lock().unwrap());
        let admitted =
            tokio::time::timeout(patience, self.gateways[g].admit_to(pool.clone(), request));
        let admitted = admitted.await;
        waiting(&mut self.books.lock().unwrap());
        let admitted = match admitted {
            Ok(Some(admitted)) => admitted,
            Ok(None) => return self.problem(format!("{cost}: the scheduler is gone")),
            Err(_) if gives_up => {
                self.books.lock().unwrap().gave_up += 1;
                return;
            }
            Err(_) => {
                let dump = self.cluster.with_order(|o| o.dump(unix_ms()));
                dump.into_iter().for_each(|line| self.log(line));
                return self.problem(format!("{cost}: not served in {:?}", asked.elapsed()));
            }
        };
        let slots = admitted.permit.slots();
        let id = pool.slot_id();
        // A background request counts as one beside interactive work, and by
        // its slots within the part of the model that such work may fill.
        let part = background_cap(self.plan.caps[model], DEFAULT_BACKGROUND_SHARE);
        let limits = [
            ("all".to_string(), 1, self.plan.ceiling),
            (whole, 1, self.plan.caps[model]),
            (
                format!("{id} slots"),
                slots,
                if background { part.max(slots) } else { 0 },
            ),
            (format!("{id} {}", person.tenant), 1, person.tenant_cap),
            (format!("{id} {}", person.key), 1, person.key_cap),
        ];
        self.note_rough();
        {
            let mut books = self.books.lock().unwrap();
            books.served.push(cost);
            if size("STORM_TRACE", 0) == 1 {
                let at = self.began.elapsed().as_millis();
                books.log.push(format!(
                    "{at}: {} serves {cost} {id} {slots} {:?}",
                    name(g),
                    admitted.admission
                ));
            }
            let rough = books.rough();
            let mut over = Vec::new();
            for (what, n, limit) in &limits {
                let held = books.held.entry(what.clone()).or_default();
                *held += n;
                if *limit > 0 && *held > *limit {
                    over.push(format!("{what}: {held} of {limit}, on {}", name(g)));
                }
            }
            if rough && !over.is_empty() {
                books.saw("too many while rough");
            }
            drop(books);
            for over in over.into_iter().filter(|_| !rough) {
                self.problem(over);
            }
        }
        let long = match dice.roll(40) {
            0 => 3_000,
            1..=4 => 400,
            _ => 40,
        };
        tokio::time::sleep(dice.ms(long)).await;
        if self.plan.grid > 0 {
            let past = self.began.elapsed().as_millis() as u64 % self.plan.grid;
            tokio::time::sleep(Duration::from_millis(self.plan.grid - past)).await;
        }
        let pardon = dice.percent(5);
        if pardon {
            admitted.permit.pardon().grant();
        }
        let mut books = self.books.lock().unwrap();
        if size("STORM_TRACE", 0) == 1 {
            let at = self.began.elapsed().as_millis();
            books.log.push(format!("{at}: {} ends {cost}", name(g)));
        }
        for (what, n, _) in &limits {
            *books.held.get_mut(what).unwrap() -= n;
        }
        if pardon {
            books.served.retain(|served| *served != cost);
        }
        drop(books);
        drop(admitted);
    }

    async fn leftovers(&self) -> Vec<String> {
        let mut left = Vec::new();
        for (g, fs) in self.gateways.iter().enumerate() {
            let (respond, rx) = oneshot::channel();
            let _ = fs.ctl.send(Ctl::Leftovers { respond });
            for what in rx.await.unwrap_or_else(|_| vec!["no scheduler".into()]) {
                left.push(format!("{}: {what}", name(g)));
            }
        }
        // What stays for good: who is live, their lines, prices.
        let dump = self.cluster.with_order(|o| o.dump(unix_ms()));
        let stays = [
            "shared", "line ", "price", "live", "ordering", "replica", "recent", "chain", "claims",
        ];
        let stays = |line: &String| stays.iter().any(|kind| line.starts_with(kind));
        left.extend(dump.into_iter().filter(|line| !stays(line)));
        left
    }

    async fn run(self) -> Shared<Books> {
        let mut others = tokio::task::JoinSet::new();
        for g in 0..self.plan.gateways {
            others.spawn(self.clone().beats(g));
        }
        others.spawn(self.clone().watch());
        // Until they know of each other each takes itself for alone.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let events = tokio::spawn(self.clone().events());
        let (people, until) = (self.people(), Instant::now() + self.plan.load);
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..self.plan.callers {
            let person = people[self.dice.roll(people.len() as u64) as usize].clone();
            callers.spawn(self.clone().caller(person, until));
        }
        if self.plan.asides {
            callers.spawn(self.clone().set_asides(until));
        }
        if self.plan.rooms {
            callers.spawn(self.clone().read_rooms(until));
        }
        tokio::time::sleep_until(until).await;
        self.log("no more requests".into());
        events.abort();
        let _ = events.await;
        self.cluster.set_failing(false);
        if self.plan.mixed {
            tokio::time::sleep(Duration::from_millis(800)).await;
            self.cluster.with_order(|o| o.old_farewell("old"));
        }
        self.alive.lock().unwrap().fill(true);
        while let Some(done) = callers.join_next().await {
            if let Err(e) = done {
                self.problem(format!("a caller failed: {e}"));
            }
        }
        self.log("all have gone".into());
        self.faulty.store(false, Ordering::Relaxed);
        // Longer than a held slot, a rest from the order and a report take.
        let mut left = Vec::new();
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            left = self.leftovers().await;
            if left.is_empty() {
                break;
            }
        }
        if !left.is_empty() {
            self.problem(format!("left over: {left:?}"));
        }
        self.all_slots_are_free().await;
        self.check_bills();
        others.abort_all();
        while others.join_next().await.is_some() {}
        self.books
    }

    async fn all_slots_are_free(&self) {
        for (model, cap) in self.plan.caps.iter().enumerate() {
            let cap = (*cap).min(self.plan.ceiling);
            let mut slots = Vec::new();
            for i in 0..cap {
                let cost = self.cost.fetch_add(1, Ordering::Relaxed);
                let request = AdmitRequest::new(Uuid::new_v4(), ["a", "b"][model], cost)
                    .model_cap(self.plan.caps[model]);
                let fs = &self.gateways[i % self.gateways.len()];
                match tokio::time::timeout(Duration::from_secs(3), fs.admit(request)).await {
                    Ok(Some(slot)) => slots.push(slot),
                    _ => return self.problem(format!("only {i} slots of {cap} can be had")),
                }
            }
        }
    }

    fn check_bills(&self) {
        let mut wrong = Vec::new();
        {
            let books = self.books.lock().unwrap();
            for (bill, n) in books.settled.iter().filter(|(_, n)| **n > 1) {
                wrong.push(format!("{bill} was billed {n} times"));
            }
            let not: Vec<&u32> = books
                .served
                .iter()
                .filter(|cost| !books.settled.contains_key(&u64::from(**cost)))
                .collect();
            // On claims for a while nobody bills in the order.
            let times = |fs: &FairShare| fs.stats().order.times_set_aside.load(Ordering::Relaxed);
            let left = self.gateways.iter().any(|fs| times(fs) > 0);
            if self.plan.is_clean() && !left && !self.plan.asides && !not.is_empty() {
                wrong.push(format!(
                    "{} of {} not billed: {not:?}",
                    not.len(),
                    books.served.len()
                ));
            }
        }
        wrong.into_iter().for_each(|wrong| self.problem(wrong));
    }
}

fn size(name: &str, otherwise: u64) -> u64 {
    let set = std::env::var(format!("OBLETH_TEST_{name}")).ok();
    set.and_then(|n| n.parse().ok()).unwrap_or(otherwise)
}

/// The plan, what went wrong and what was seen on the way.
fn one(seed: u64) -> (String, Vec<String>, BTreeMap<&'static str, usize>) {
    one_with(seed, |plan| plan)
}

fn one_with(
    seed: u64,
    change: fn(Plan) -> Plan,
) -> (String, Vec<String>, BTreeMap<&'static str, usize>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    // What led to a panic is told too.
    struct Tell(Shared<Books>);
    impl Drop for Tell {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let books = self.0.lock().unwrap_or_else(|e| e.into_inner());
                let lines = size("STORM_LINES", 40) as usize;
                let from = books.log.len().saturating_sub(lines);
                books.log[from..]
                    .iter()
                    .for_each(|line| println!("  {line}"));
            }
        }
    }
    runtime.block_on(async move {
        let world = World::start(seed, change);
        let _tell = Tell(world.books.clone());
        let (plan, stats) = (world.plan.clone(), world.gateways.clone());
        let books = world.run().await;
        let mut books = books.lock().unwrap();
        let total = |of: fn(&OrderStats) -> &AtomicU64| -> usize {
            let one = |fs: &FairShare| of(&fs.stats.order).load(Ordering::Relaxed) as usize;
            stats.iter().map(one).sum()
        };
        for (what, n) in [
            ("served", books.served.len()),
            ("gave up", books.gave_up),
            ("left the order", total(|o| &o.left)),
            ("more than it could do", total(|o| &o.times_set_aside)),
            ("started over", total(|o| &o.restarts)),
            ("returned", total(|o| &o.returned)),
        ] {
            *books.seen.entry(what).or_default() += n;
        }
        let mut told = format!("seed {seed}: {plan:?}\n");
        if !books.problems.is_empty() {
            let until = books.log.iter().position(|l| l.contains("PROBLEM"));
            let from = until
                .unwrap_or(0)
                .saturating_sub(size("STORM_LINES", 40) as usize);
            let lines = books
                .log
                .iter()
                .skip(from)
                .take(size("STORM_LINES", 40) as usize + 20);
            told += &lines.map(|line| format!("  {line}\n")).collect::<String>();
        }
        (told, books.problems.clone(), books.seen.clone())
    })
}

#[test]
fn whatever_happens_every_request_is_served_once_and_nothing_is_left() {
    let (first, seeds) = (size("STORM_FIRST_SEED", 0), size("STORM_SEEDS", 60));
    let next = AtomicU64::new(first);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let results = std::thread::scope(|scope| {
        let work = || {
            let mut results = Vec::new();
            loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= first + seeds {
                    return results;
                }
                let done = std::panic::catch_unwind(|| one(seed));
                results.push(done.unwrap_or_else(|_| {
                    let failed = vec!["it panicked".to_string()];
                    (
                        format!(
                            "seed {seed}: {:?} panicked\n",
                            Plan::new(&Dice::new(seed)).strained(seed)
                        ),
                        failed,
                        BTreeMap::new(),
                    )
                }));
            }
        };
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        let done = threads.into_iter().flat_map(|t| t.join().unwrap());
        done.collect::<Vec<_>>()
    });
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut bad = Vec::new();
    for (told, problems, of_one) in &results {
        for (what, n) in of_one {
            *seen.entry(what).or_default() += n;
        }
        if !problems.is_empty() {
            bad.push(told.as_str());
        }
    }
    println!("{seen:?}");
    assert!(
        bad.is_empty(),
        "{} of {seeds} runs went wrong:\n{}",
        bad.len(),
        bad[..bad.len().min(6)].join("\n")
    );
}

/// Requests of a background pool whose servers have no room are not sent, and
/// may wait for hours while others come and give up.
#[tokio::test(start_paused = true)]
async fn requests_that_gave_up_unsent_are_forgotten() {
    let cluster = InMemoryCluster::new();
    let capacity = Arc::new(StaticCapacity::new(100));
    let fs = FairShare::start(capacity, FairshareAlgorithm::Weighted, 32);
    let config = SharedSlotsConfig {
        shared_order: true,
        ..SharedSlotsConfig::default()
    };
    fs.enable_shared_slots(Arc::new(cluster.gateway("gw-0")), config);
    cluster.join_order("gw-0", FairshareAlgorithm::Weighted, &fs);
    cluster.gateway("gw-1");
    cluster.join_order_with("gw-1", FairshareAlgorithm::Weighted, |_| {});
    fs.set_fleet(2, true);
    let pool = PoolKey::Background("m".into());
    let request = || AdmitRequest::new(Uuid::from_u128(1), "m".to_string(), 1).model_cap(8);
    let runs = fs.admit_to(pool.clone(), request()).await.unwrap();
    let load = ServerLoad {
        room: 0,
        queueing: true,
    };
    let full = HashMap::from([("m".to_string(), load)]);
    fs.set_server_room(full, Duration::from_secs(3_600));
    let waits = tokio::spawn({
        let (fs, pool) = (fs.clone(), pool.clone());
        async move { fs.admit_to(pool, request()).await }
    });
    for _ in 0..1_000 {
        let gone = fs.admit_to(pool.clone(), request());
        let gone = tokio::time::timeout(Duration::from_millis(100), gone).await;
        assert!(gone.is_err());
    }
    let (respond, rx) = oneshot::channel();
    let _ = fs.ctl.send(Ctl::Leftovers { respond });
    let left = rx.await.unwrap();
    let unsent = left.iter().find(|l| l.contains("unsent")).unwrap();
    let n: usize = unsent.split(' ').find_map(|w| w.parse().ok()).unwrap();
    assert!(n <= ORDER_BATCH + 1, "{left:?}");
    waits.abort();
    drop(runs);
}

/// The backend is too slow for so many short requests: the order is left, and
/// tried again less and less often while nothing changes. Once there are few
/// it comes back and stays.
#[tokio::test(start_paused = true)]
async fn an_order_that_stays_too_much_is_tried_less_and_less_often() {
    let dice = Dice::new(1);
    let plan = Plan {
        gateways: 3,
        caps: [24, 5],
        ceiling: 1_000,
        trip: 1,
        faults: 0,
        leave: 0,
        capped: false,
        sessions: false,
        background: false,
        mixed: false,
        wild: false,
        callers: 90,
        load: Duration::from_secs(300),
        busy: 3_000,
        ..Plan::new(&dice)
    };
    let world = World::of(dice, plan);
    let mut others = tokio::task::JoinSet::new();
    for g in 0..3 {
        others.spawn(world.clone().beats(g));
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    let left = || -> u64 {
        let one = |fs: &FairShare| fs.stats().order.times_set_aside.load(Ordering::Relaxed);
        world.gateways.iter().map(one).sum()
    };
    let all_on = || {
        let on = |fs: &FairShare| fs.stats().order.on.load(Ordering::Relaxed);
        let whole = |fs: &FairShare| fs.stats().order.models_aside().is_empty();
        world.gateways.iter().all(|fs| on(fs) && whole(fs))
    };
    let people = world.people();
    let load = |callers: usize, secs: u64| {
        let until = Instant::now() + Duration::from_secs(secs);
        let mut set = tokio::task::JoinSet::new();
        for n in 0..callers {
            let person = people[n % people.len()].clone();
            set.spawn(world.clone().caller(person, until));
        }
        set
    };
    let mut times = Vec::new();
    for _ in 0..3 {
        let before = left();
        load(world.plan.callers, 100).join_all().await;
        times.push(left() - before);
    }
    // Every time as soon as at first it would be 36 or so.
    assert!((1..=26).contains(&times[2]), "{times:?}");
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(all_on());
    let before = left();
    load(6, 30).join_all().await;
    assert!(all_on());
    assert_eq!(left(), before);
    let problems = &world.books.lock().unwrap().problems;
    assert!(problems.is_empty(), "{problems:?}");
    others.abort_all();
}

/// The servers' room changes all the time and nothing else goes wrong, so no
/// report puts right what a call took out of the line too late.
#[test]
fn nobody_gets_lost_while_the_servers_room_changes() {
    let first = size("STORM_FIRST_SEED", 0);
    let mut bad = Vec::new();
    for seed in first..first + size("STORM_ROOMS", 12) {
        let (told, problems, _) = one_with(seed, Plan::with_rooms);
        if !problems.is_empty() {
            bad.push(told);
        }
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
}
