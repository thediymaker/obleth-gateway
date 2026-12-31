//! The shared order over a network that fails, with gateways that come, go
//! and stand still: nobody gets a slot too many, none is lost, everybody is
//! served, and each request is billed once.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::network::{Fate, Lane, Network, Sent};
use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::{OrderCaller, OrderEnd};
use obleth_fairshare::shared::{OrderCall, ORDER_BATCH};
use obleth_fairshare::{
    AdmitRequest, FairShare, InMemoryCluster, OrderState, PoolKey, ServerLoad, SharedSlotsConfig,
    SlotMode, StaticCapacity, Stats,
};
use uuid::Uuid;

const ALGORITHM: FairshareAlgorithm = FairshareAlgorithm::Hierarchical;
const MODEL: &str = "m";

fn unix_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap().as_millis() as u64
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn config() -> SharedSlotsConfig {
    SharedSlotsConfig {
        shared_order: true,
        // Nothing puts a count right behind a test's back.
        reconcile_interval: Duration::from_secs(600),
        recovery_interval: ms(50),
        op_timeout: ms(500),
        order_rest: ms(300),
        ..SharedSlotsConfig::default()
    }
}

struct Gateway {
    fs: FairShare,
    network: Network,
    sent: Sent,
}

struct World {
    cluster: InMemoryCluster,
    gateways: Vec<Gateway>,
    /// Who holds a slot now, and the most that ever did.
    held: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
    /// Each request has a cost of its own, by which its bill is known.
    cost: Arc<AtomicU32>,
    /// There were too many while a gateway had given the backend up, which
    /// is what giving it up means.
    excused: Arc<AtomicBool>,
}

/// A slot as its caller holds it.
struct Slot {
    held: Arc<AtomicUsize>,
    admitted: obleth_fairshare::Admitted,
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Before the permit goes back.
        self.held.fetch_sub(1, Ordering::SeqCst);
    }
}

impl World {
    /// `n` gateways that know nothing of each other yet.
    fn apart(n: usize, trip: Duration, config: SharedSlotsConfig) -> World {
        let cluster = InMemoryCluster::new();
        let gateways = (0..n).map(|i| gateway(&cluster, i, trip, &config, true));
        World {
            gateways: gateways.collect(),
            ..World::on(cluster)
        }
    }

    fn on(cluster: InMemoryCluster) -> World {
        World {
            cluster,
            gateways: Vec::new(),
            held: Arc::default(),
            most: Arc::default(),
            cost: Arc::new(AtomicU32::new(1000)),
            excused: Arc::default(),
        }
    }

    /// The first `n` gateways are live, as all of them hear.
    fn fleet(&self, n: usize) {
        for i in 0..self.gateways.len() {
            if i < n {
                self.cluster.revive(&format!("gw-{i}"));
            } else {
                self.cluster.kill(&format!("gw-{i}"));
            }
        }
        for g in &self.gateways[..n] {
            g.fs.set_fleet(n, true);
        }
    }

    async fn all_on(&self) {
        for g in &self.gateways {
            let stats = g.fs.stats();
            until("the order is on", || stats.order.on.load(Ordering::Relaxed)).await;
        }
    }

    async fn admit(&self, gateway: usize, request: AdmitRequest) -> Option<Slot> {
        let one = self.caller(gateway);
        one.admit(request).await
    }

    fn caller(&self, gateway: usize) -> Caller {
        Caller {
            fs: self.gateways[gateway].fs.clone(),
            held: self.held.clone(),
            most: self.most.clone(),
            cost: self.cost.clone(),
            all: self.gateways.iter().map(|g| g.fs.stats()).collect(),
            excused: self.excused.clone(),
        }
    }

    /// `loops` callers of `tenant`, each sending its next request when the
    /// last one ends; how many were served.
    fn load(
        &self,
        gateway: usize,
        tenant: Uuid,
        loops: usize,
        cap: usize,
        hold: Duration,
        stop: &Arc<AtomicBool>,
    ) -> Arc<AtomicUsize> {
        self.load_of(MODEL, gateway, tenant, loops, cap, hold, stop)
    }

    #[allow(clippy::too_many_arguments)]
    fn load_of(
        &self,
        model: &'static str,
        gateway: usize,
        tenant: Uuid,
        loops: usize,
        cap: usize,
        hold: Duration,
        stop: &Arc<AtomicBool>,
    ) -> Arc<AtomicUsize> {
        let served = Arc::new(AtomicUsize::new(0));
        for _ in 0..loops {
            let (caller, stop, served) = (self.caller(gateway), stop.clone(), served.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let request = AdmitRequest::new(tenant, model, 0).model_cap(cap);
                    let Some(slot) = caller.admit(request).await else {
                        return;
                    };
                    tokio::time::sleep(hold).await;
                    served.fetch_add(1, Ordering::Relaxed);
                    drop(slot);
                }
            });
        }
        served
    }

    /// Everybody has gone: no slot may be left, and all of them can be had.
    async fn drained(&self, what: &str, cap: usize) {
        let left = || {
            let of = |g: &Gateway| {
                let stats = g.fs.stats();
                let queued = stats.queued.load(Ordering::Relaxed);
                (queued, stats.in_flight.load(Ordering::Relaxed))
            };
            let here: Vec<(i64, usize)> = self.gateways.iter().map(of).collect();
            (here, self.cluster.global_in_flight())
        };
        let began = Instant::now();
        while left() != (vec![(0, 0); self.gateways.len()], 0) {
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "{what}: waiting and running on each, and in the cluster: {:?}",
                left()
            );
            tokio::time::sleep(ms(2)).await;
        }
        let request = || AdmitRequest::new(Uuid::new_v4(), MODEL, 0).model_cap(cap);
        let mut slots = Vec::new();
        for _ in 0..cap {
            let slot = tokio::time::timeout(Duration::from_secs(5), self.admit(0, request()));
            slots.push(
                slot.await
                    .unwrap_or_else(|_| panic!("{what}: a slot is missing")),
            );
        }
    }

    /// Nobody ever had a slot too many.
    fn check_slots(&self, what: &str) {
        let most = self.most.load(Ordering::SeqCst);
        let excused = self.excused.load(Ordering::Relaxed);
        assert!(most <= CAP || excused, "{what}: {most} slots of {CAP}");
    }

    /// What every gateway sent keeps to the rules.
    fn check_calls(&self, what: &str) {
        for g in &self.gateways {
            let sent = g.sent.lock().unwrap();
            let mut last = 0;
            let mut releases = HashMap::new();
            let mut arrivals = HashSet::new();
            let mut reports = HashSet::new();
            for (epoch, call) in sent.iter() {
                assert!(*epoch >= last, "{what}: epoch {epoch} after {last}");
                assert!(*epoch < 1 << 53, "{what}: epoch {epoch}");
                last = *epoch;
                for r in call.ended() {
                    // Not under a later epoch either.
                    let OrderEnd::Settle { cost, .. } = r.end else {
                        continue;
                    };
                    if let Some(before) = releases.insert(cost.to_bits(), (*epoch, r)) {
                        panic!("{what}: released twice: {before:?} and {epoch} {r:?}");
                    }
                }
                assert!(call.arrived().len() <= ORDER_BATCH);
                for w in call.arrived() {
                    let new = arrivals.insert((*epoch, w.id, w.line));
                    assert!(new, "{what}: arrived twice: {epoch} {w:?}");
                }
                assert!(call.gone().len() <= ORDER_BATCH);
                if let OrderCall::Reconcile { .. } = call {
                    assert!(
                        reports.insert(*epoch),
                        "{what}: reported twice under {epoch}"
                    );
                }
            }
        }
    }
}

#[derive(Clone)]
struct Caller {
    fs: FairShare,
    held: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
    cost: Arc<AtomicU32>,
    all: Vec<Arc<Stats>>,
    excused: Arc<AtomicBool>,
}

impl Caller {
    async fn admit(&self, mut request: AdmitRequest) -> Option<Slot> {
        if request.cost == 0 {
            request.cost = self.cost.fetch_add(1, Ordering::Relaxed);
        }
        let admitted = self.fs.admit(request).await?;
        let now = self.held.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        if now > CAP && self.all.iter().any(|s| s.mode() == SlotMode::Fallback) {
            self.excused.store(true, Ordering::Relaxed);
        }
        Some(Slot {
            held: self.held.clone(),
            admitted,
        })
    }
}

fn gateway(
    cluster: &InMemoryCluster,
    i: usize,
    trip: Duration,
    config: &SharedSlotsConfig,
    pokes: bool,
) -> Gateway {
    let name = format!("gw-{i}");
    let fs = FairShare::start(Arc::new(StaticCapacity::new(4096)), ALGORITHM, 32);
    let (network, sent) = Network::new(Arc::new(cluster.gateway(&name)), trip).recording();
    fs.enable_shared_slots(Arc::new(network.clone()), config.clone());
    cluster.subscribe(&fs);
    if pokes {
        cluster.join_order(&name, ALGORITHM, &fs);
    } else {
        cluster.join_order_with(&name, ALGORITHM, |_| {});
    }
    Gateway { fs, network, sent }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while !ok() {
            tokio::time::sleep(ms(2)).await;
        }
    });
    let ok = waited.await.is_ok();
    assert!(ok, "timed out waiting for: {what}");
}

fn is(call: &OrderCall, kind: &str) -> bool {
    match call {
        OrderCall::Arrive { .. } => kind == "arrive",
        OrderCall::Release(_) => kind == "release",
        OrderCall::Leave(_) => kind == "leave",
        OrderCall::Poll { .. } => kind == "poll",
        OrderCall::Reconcile { .. } => kind == "reconcile",
        OrderCall::Seed { .. } => kind == "seed",
        OrderCall::Exchange(_) => match kind {
            "arrive" => !call.arrived().is_empty(),
            "release" => !call.ended().is_empty(),
            "leave" => !call.gone().is_empty(),
            _ => false,
        },
    }
}

const CAP: usize = 6;

/// One call of `kind` suffers `fate` while three gateways are busy.
async fn one_fault(kind: &'static str, fate: Fate) {
    let what = format!("{kind} {fate:?}");
    let world = World::apart(3, Duration::from_micros(300), config());
    let hit = Arc::new(AtomicUsize::new(0));
    // The first report and the first seeds are among them.
    let nth = match kind {
        "reconcile" | "seed" => 1,
        "leave" => 2,
        _ => 5,
    };
    let (count, mut seen) = (hit.clone(), 0);
    world.gateways[0].network.rule(move |call| {
        seen += usize::from(is(call, kind));
        if is(call, kind) && seen == nth {
            count.fetch_add(1, Ordering::Relaxed);
            return fate;
        }
        Fate::Fine
    });
    let stop = Arc::new(AtomicBool::new(false));
    let tenants = [Uuid::new_v4(), Uuid::new_v4()];
    let mut served = Vec::new();
    for i in 0..3 {
        for tenant in tenants {
            served.push(world.load(i, tenant, 4, CAP, ms(3), &stop));
        }
    }
    // Some give up, so that there is somebody to leave the line.
    let (impatient, stopped) = (world.caller(0), stop.clone());
    tokio::spawn(async move {
        while !stopped.load(Ordering::Relaxed) {
            let request = AdmitRequest::new(tenants[0], MODEL, 0).model_cap(CAP);
            if let Ok(None) = tokio::time::timeout(ms(2), impatient.admit(request)).await {
                return;
            }
        }
    });
    tokio::time::sleep(ms(20)).await;
    // Somebody is far ahead when the three meet, to seed from.
    let ahead = AdmitRequest::new(Uuid::new_v4(), MODEL, 50_000).model_cap(CAP);
    let ahead = world.admit(0, ahead).await.unwrap();
    ahead.admitted.permit.pardon().grant();
    drop(ahead);
    world.fleet(3);
    world.all_on().await;
    // Each let in its own until now.
    until("few enough", || world.held.load(Ordering::SeqCst) <= CAP).await;
    tokio::time::sleep(ms(20)).await;
    world.most.store(0, Ordering::SeqCst);
    until(&what, || hit.load(Ordering::Relaxed) == 1).await;
    tokio::time::sleep(ms(900)).await;
    go_on(&what, &served).await;
    for g in &world.gateways {
        assert_eq!(g.fs.stats().mode(), SlotMode::Shared, "{what}");
        assert!(g.fs.stats().order.on.load(Ordering::Relaxed), "{what}");
    }
    stop.store(true, Ordering::Relaxed);
    let restarts = &world.gateways[0].fs.stats().order.restarts;
    let restarts = restarts.load(Ordering::Relaxed);
    if kind == "reconcile" {
        // On the way in there is nothing to start over.
        assert!(restarts <= 1, "{what}: {restarts}");
    } else {
        // On a machine that is slow by itself there may be more.
        assert!((1..=3).contains(&restarts), "{what}: {restarts}");
    }
    world.drained(&what, CAP).await;
    world.check_calls(&what);
    world.check_slots(&what);
}

const FATES: [Fate; 5] = [
    Fate::ReportedFailed,
    Fate::Unanswered,
    Fate::Late(Duration::from_millis(60)),
    Fate::AnsweredLate(Duration::from_millis(650)),
    Fate::Lost,
];

macro_rules! one_fault {
    ($($name:ident: $kind:literal,)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            let worlds = FATES.map(|fate| tokio::spawn(one_fault($kind, fate)));
            for world in worlds {
                world.await.unwrap();
            }
        }
    )*};
}

one_fault! {
    a_lost_arrival_is_made_up_for: "arrive",
    a_lost_release_is_made_up_for: "release",
    a_lost_poll_is_made_up_for: "poll",
    a_lost_goodbye_is_made_up_for: "leave",
    a_lost_report_is_made_up_for: "reconcile",
    a_lost_seed_is_made_up_for: "seed",
}

fn count(calls: &Sent) -> usize {
    calls.lock().unwrap().len()
}

fn restarts(g: &Gateway) -> u64 {
    g.fs.stats().order.restarts.load(Ordering::Relaxed)
}

/// Three busy gateways, on `cap` slots, until `stop`; how many each has
/// served.
fn busy(world: &World, cap: usize, stop: &Arc<AtomicBool>) -> Vec<Arc<AtomicUsize>> {
    let tenant = Uuid::new_v4();
    (0..world.gateways.len())
        .map(|i| world.load(i, tenant, 6, cap, ms(3), stop))
        .collect()
}

/// Each of them is served some more, soon.
async fn go_on(what: &str, served: &[Arc<AtomicUsize>]) {
    let before = read(served);
    let on = |(now, before): (&usize, &usize)| *now > before + 5;
    until(what, || read(served).iter().zip(&before).all(on)).await;
}

fn read(served: &[Arc<AtomicUsize>]) -> Vec<usize> {
    served.iter().map(|n| n.load(Ordering::Relaxed)).collect()
}

/// A gateway whose process stands still for longer than a call may take
/// finds answers that are all there, and too old.
#[test]
fn a_frozen_gateway_uses_no_old_slot() {
    let runtime = |threads| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap()
    };
    let (frozen, others) = (runtime(1), runtime(4));
    others.block_on(async {
        let mut world = World::on(InMemoryCluster::new());
        for i in 0..3 {
            let _in = (i == 0).then(|| frozen.enter());
            let trip = Duration::from_micros(300);
            let one = gateway(&world.cluster, i, trip, &config(), true);
            world.gateways.push(one);
        }
        world.fleet(3);
        world.all_on().await;
        let stop = Arc::new(AtomicBool::new(false));
        let mine = {
            let _in = frozen.enter();
            world.load(0, Uuid::new_v4(), 12, CAP, ms(2), &stop)
        };
        let theirs = world.load(1, Uuid::new_v4(), 12, CAP, ms(2), &stop);
        // Until it was caught with a call on its way.
        for i in 0..10 {
            if i >= 3 && restarts(&world.gateways[0]) > 0 {
                break;
            }
            tokio::time::sleep(ms(150)).await;
            frozen.spawn(async { std::thread::sleep(ms(650)) });
            tokio::time::sleep(ms(20)).await;
            let before = theirs.load(Ordering::Relaxed);
            tokio::time::sleep(ms(600)).await;
            let served = theirs.load(Ordering::Relaxed) - before;
            assert!(served > 20, "the others had only {served} requests served");
        }
        go_on("it comes back", &[mine]).await;
        assert!(restarts(&world.gateways[0]) > 0, "it used an old answer");
        stop.store(true, Ordering::Relaxed);
        world.drained("frozen", CAP).await;
        world.check_calls("frozen");
        world.check_slots("frozen");
    });
    frozen.shutdown_background();
}

/// Whether a gateway knows that it hears no pokes or believes it does,
/// everybody is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_waits_for_a_lost_poke() {
    for believes in [false, true] {
        let cluster = InMemoryCluster::new();
        let gateways = (0..3).map(|i| gateway(&cluster, i, ms(0), &config(), false));
        let world = World {
            gateways: gateways.collect(),
            ..World::on(cluster)
        };
        for g in &world.gateways {
            g.fs.set_poke_listening(believes);
        }
        world.fleet(3);
        world.all_on().await;
        // One request each on the two that do not have the slot.
        let slot = world.admit(0, AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(1));
        let slot = slot.await;
        let waiting: Vec<_> = (1..3)
            .map(|i| {
                let caller = world.caller(i);
                tokio::spawn(async move {
                    let request = AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(1);
                    drop(caller.admit(request).await);
                })
            })
            .collect();
        tokio::time::sleep(ms(50)).await;
        let began = Instant::now();
        drop(slot);
        for waiting in waiting {
            waiting.await.unwrap();
        }
        // Two turns.
        let (took, most) = (began.elapsed(), if believes { ms(450) } else { ms(150) });
        assert!(took < most, "{took:?}, believes {believes}");
        let stop = Arc::new(AtomicBool::new(false));
        let served = busy(&world, CAP, &stop);
        go_on("no pokes", &served).await;
        stop.store(true, Ordering::Relaxed);
        world.drained("no pokes", CAP).await;
    }
}

/// The model's servers are full for a moment: a background request leaves the
/// line and comes back at once. The call that takes it out arrives after the
/// one that puts it in again, and must not take it out a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_goodbye_does_not_hit_who_has_come_back() {
    let world = World::apart(2, ms(0), config());
    world.fleet(2);
    world.all_on().await;
    let background = || {
        let request = AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(1);
        let pool = PoolKey::Background(MODEL.into());
        (pool, request.background_share(1.0))
    };
    let room = |room| {
        let load = ServerLoad {
            room,
            queueing: false,
        };
        let rooms = HashMap::from([(MODEL.to_string(), load)]);
        let one = &world.gateways[1].fs;
        one.set_server_room(rooms, Duration::from_secs(600));
    };
    let (pool, request) = background();
    let slot = world.gateways[0].fs.admit_to(pool, request).await;
    room(4);
    let waiting = {
        let ((pool, request), fs) = (background(), world.gateways[1].fs.clone());
        tokio::spawn(async move { fs.admit_to(pool, request).await })
    };
    let count = |kind| {
        let sent = world.gateways[1].sent.lock().unwrap();
        sent.iter().filter(|(_, call)| is(call, kind)).count()
    };
    until("it is in line", || count("arrive") == 1).await;
    tokio::time::sleep(ms(50)).await;
    world.gateways[1]
        .network
        .rule(|call| match is(call, "leave") {
            true => Fate::Overtaken(ms(200)),
            false => Fate::Fine,
        });
    room(0);
    until("it leaves", || count("leave") == 1).await;
    room(4);
    until("it is back", || count("arrive") == 2).await;
    tokio::time::sleep(ms(400)).await;
    drop(slot);
    let served = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    let served = served.expect("it has its place").unwrap();
    assert!(served.is_some());
    world.check_calls("a late goodbye");
}

/// The regular report overtakes the answer to a poll, which then no longer
/// counts: the gateway goes on asking for offers all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_report_during_a_poll_does_not_end_the_polls() {
    let config = SharedSlotsConfig {
        // A report every 12 of them, and with somebody waiting every 60,
        // which would make up for the polls.
        reconcile_interval: ms(50),
        ..config()
    };
    let world = World::apart(2, ms(0), config);
    world.fleet(2);
    world.all_on().await;
    let quiet = &world.gateways[1];
    let late = |call: &OrderCall| match is(call, "poll") {
        true => Fate::AnsweredLate(ms(200)),
        false => Fate::Fine,
    };
    quiet.network.rule(late);
    let reports = || {
        let sent = quiet.sent.lock().unwrap();
        sent.iter().filter(|(_, c)| is(c, "reconcile")).count()
    };
    let before = reports();
    until("it reported during a poll", || {
        quiet.fs.poke();
        reports() > before + 1
    })
    .await;
    quiet.network.no_rule();
    tokio::time::sleep(ms(250)).await;

    let request = || AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(1);
    let slot = world.admit(0, request()).await;
    let caller = world.caller(1);
    let waiting = tokio::spawn(async move { caller.admit(request()).await.is_some() });
    tokio::time::sleep(ms(50)).await;
    assert!(!waiting.is_finished());
    drop(slot);
    let served = tokio::time::timeout(ms(1000), waiting).await;
    assert!(served.expect("it asks for its offer").unwrap());
    world.drained("a report during a poll", 1).await;
}

/// A gateway that only runs long requests makes no call that would tell it
/// that Redis lost everything. Its heartbeat finds out and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_runs_is_reported_again_to_a_backend_that_forgot_it() {
    let world = World::apart(2, ms(5), config());
    world.fleet(2);
    world.all_on().await;
    let request = || AdmitRequest::new(Uuid::new_v4(), MODEL, 0).model_cap(1);
    let long = world.admit(0, request()).await;
    world.cluster.forget();
    world.gateways[0].fs.report_again();
    // Twice, as a report may be on its way already.
    world.gateways[0].fs.report_again();
    let pool = format!("m:{MODEL}");
    until("its slot is counted", || {
        world.cluster.held("gw-0", &pool) == 1
    })
    .await;
    let caller = world.caller(1);
    let other = tokio::spawn(async move { caller.admit(request()).await.is_some() });
    tokio::time::sleep(ms(300)).await;
    assert!(!other.is_finished(), "there is one slot");
    drop(long);
    let served = tokio::time::timeout(ms(2_000), other).await;
    assert!(served.expect("its slot is free").unwrap());
    world.drained("a backend that forgot", 1).await;
}

/// A session's step ends while its gateway enters the order: the bill goes
/// there, and the slot is not kept here for the next step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sessions_step_that_ends_on_the_way_in_is_billed() {
    let world = World::apart(2, ms(100), config());
    let affinity = obleth_config::SessionAffinityConfig {
        hold: Duration::from_secs(5),
        ..Default::default()
    };
    let g = &world.gateways[0];
    g.fs.set_session_affinity(Some(affinity));
    let tenant = Uuid::new_v4();
    let step = || {
        AdmitRequest::new(tenant, MODEL, 0)
            .model_cap(4)
            .session("s".to_string())
    };
    drop(world.admit(0, step()).await);
    let second = world.admit(0, step()).await.unwrap();
    let cost = f64::from(world.cost.load(Ordering::Relaxed) - 1);
    world.fleet(2);
    until("it reports", || count(&g.sent) > 0).await;
    drop(second);
    world.all_on().await;
    let billed = |call: &OrderCall| {
        let is_it = |end: &OrderEnd| matches!(end, OrderEnd::Settle { cost: c, .. } if *c == cost);
        call.ended().iter().any(|r| is_it(&r.end))
    };
    until("it is billed", || {
        g.sent.lock().unwrap().iter().any(|(_, call)| billed(call))
    })
    .await;
    world.drained("a session on the way in", 4).await;
}

/// A gateway that takes no part comes while another is on its way into the
/// order. It is told so once, and does not go in when its report is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_hears_on_the_way_in_that_not_all_take_part_stays_out() {
    let world = World::apart(2, ms(100), config());
    world.fleet(2);
    for g in &world.gateways {
        until("it reports", || count(&g.sent) > 0).await;
        g.fs.set_fleet(2, false);
    }
    let stays_out = || {
        let mut all = world.gateways.iter().map(|g| g.fs.stats());
        all.all(|s| !s.order.on.load(Ordering::Relaxed) && s.mode() != SlotMode::Fallback)
    };
    stays("each has its own order", ms(400), stays_out).await;
    // By claims, and the cluster counts them.
    let request = || AdmitRequest::new(Uuid::new_v4(), MODEL, 0).model_cap(1);
    let slot = world.admit(0, request()).await;
    assert_eq!(world.cluster.held("gw-0", &format!("m:{MODEL}")), 1);
    let caller = world.caller(1);
    let other = tokio::spawn(async move { caller.admit(request()).await.is_some() });
    tokio::time::sleep(ms(300)).await;
    assert!(!other.is_finished(), "there is one slot");
    drop(slot);
    let served = tokio::time::timeout(ms(2_000), other).await;
    assert!(served.expect("its slot is free").unwrap());

    world.fleet(2);
    world.all_on().await;
    world.drained("not all took part", 1).await;
}

/// A slot of a model that is set aside is given back while a report is under
/// way, and the order ends before the answer: what is counted next is without
/// that slot, which is not given back once more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slot_put_off_by_a_report_is_given_back_once() {
    let config = SharedSlotsConfig {
        // A report every 12 of them.
        reconcile_interval: ms(50),
        ..config()
    };
    let world = World::apart(2, ms(0), config);
    world.fleet(2);
    world.all_on().await;
    let g = &world.gateways[0];
    let pool = format!("m:{MODEL}");
    // Of one tenant, or the second release would find nothing to give back.
    let tenant = Uuid::new_v4();
    let request = || AdmitRequest::new(tenant, MODEL, 0).model_cap(4);
    let stays_here = world.admit(0, request()).await;
    let ends = world.admit(0, request()).await;
    world.cluster.with_order(|order| {
        let by = OrderCaller {
            gateway: "gw-0".into(),
            algorithm: ALGORITHM,
            epoch: g.sent.lock().unwrap().last().unwrap().0,
        };
        let aside = [(pool.clone(), 60_000)];
        order.poll(&by, unix_ms(), &[], &[], 0, &aside).unwrap();
    });
    g.fs.report_again();
    let stats = [g.fs.stats()];
    until("it is set aside", || {
        aside(&stats).is_some_and(|models| models == [MODEL])
    })
    .await;

    let late = |call: &OrderCall| match is(call, "reconcile") {
        true => Fate::AnsweredLate(ms(200)),
        false => Fate::Fine,
    };
    g.network.rule(late);
    let reports = || {
        let sent = g.sent.lock().unwrap();
        sent.iter().filter(|(_, c)| is(c, "reconcile")).count()
    };
    let before = reports();
    until("it reports", || reports() > before).await;
    drop(ends);
    tokio::time::sleep(ms(50)).await;
    g.fs.set_fleet(2, false);
    // Looked at all the time, as the next count makes up for it.
    for _ in 0..400 {
        tokio::time::sleep(ms(1)).await;
        assert!(world.cluster.held("gw-0", &pool) > 0, "one still runs");
    }
    assert_eq!(world.cluster.held("gw-0", &pool), 1);
    drop(stays_here);
    until("it is given back", || {
        world.cluster.held("gw-0", &pool) == 0
    })
    .await;
}

/// Whatever a gateway of that name sent before, its successor is heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epochs_rise_over_a_restart() {
    let mut world = World::apart(2, ms(0), config());
    world.fleet(2);
    world.all_on().await;
    let last = |g: &Gateway| g.sent.lock().unwrap().last().unwrap().0;
    let before = last(&world.gateways[0]);
    world.gateways[0] = gateway(&world.cluster, 0, ms(0), &config(), true);
    world.fleet(2);
    world.all_on().await;
    let after = last(&world.gateways[0]);
    assert!(after > before, "{after} after {before}");

    // The clock went back in between, by four months and by three centuries.
    for ahead in [10_000_000_000, 10_000_000_000_000] {
        let by = OrderCaller {
            gateway: "gw-0".into(),
            algorithm: ALGORITHM,
            epoch: last(&world.gateways[0]) + ahead,
        };
        let known = by.epoch;
        world.cluster.with_order(|order| {
            let now = unix_ms();
            order.reconcile(&by, now, &[], false).unwrap();
        });
        world.gateways[0] = gateway(&world.cluster, 0, ms(0), &config(), true);
        world.fleet(2);
        world.all_on().await;
        assert!(last(&world.gateways[0]) > known);
        assert!(count(&world.gateways[0].sent) < 40);
        world.check_calls("a clock that went back");
    }
    world.drained("restarted", CAP).await;
}

/// However often it is told that something is left to do, a gateway does
/// not call without a pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn there_is_always_more_and_no_busy_loop() {
    let world = World::apart(2, ms(0), config());
    world.fleet(2);
    world.all_on().await;
    world.gateways[0].network.rule(|_| Fate::More);
    let request = || AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(1);
    let slot = world.admit(0, request()).await;
    let next = world.caller(0);
    let next = tokio::spawn(async move { next.admit(request()).await.is_some() });
    let before = count(&world.gateways[0].sent);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let calls = count(&world.gateways[0].sent) - before;
    assert!(calls < 200, "{calls} calls in a second");
    drop(slot);
    assert!(next.await.unwrap());
}

/// The backend answers nothing, or fails at all, some or one kind of calls,
/// for as long as it likes: requests are served all the same, and it is not
/// asked without a pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_fails_for_ever_and_no_busy_loop() {
    let mut worlds = Vec::new();
    for fate in [Fate::ReportedFailed, Fate::ScriptFails, Fate::Lost] {
        for only in [
            None,
            Some("arrive"),
            Some("release"),
            Some("poll"),
            Some("reconcile"),
        ] {
            worlds.push(tokio::spawn(async move {
                let what = format!("{only:?} {fate:?}");
                let world = World::apart(3, ms(0), config());
                world.fleet(3);
                world.all_on().await;
                for g in &world.gateways {
                    g.network.rule(move |call| match only {
                        Some(kind) if !is(call, kind) => Fate::Fine,
                        _ => fate,
                    });
                }
                let beats = beats(&world);
                let stop = Arc::new(AtomicBool::new(false));
                let served = busy(&world, CAP, &stop);
                tokio::time::sleep(ms(500)).await;
                let before: Vec<usize> = world.gateways.iter().map(|g| count(&g.sent)).collect();
                tokio::time::sleep(Duration::from_secs(1)).await;
                for (i, g) in world.gateways.iter().enumerate() {
                    let failed = |(_, call): &&(u64, OrderCall)| only.is_none_or(|k| is(call, k));
                    let sent = g.sent.lock().unwrap();
                    let failed = sent[before[i]..].iter().filter(failed).count();
                    assert!(failed < 150, "{what}: {failed} failed calls in a second");
                }
                go_on(&what, &served).await;
                for g in &world.gateways {
                    g.network.no_rule();
                }
                stop.store(true, Ordering::Relaxed);
                world.all_on().await;
                beats.abort();
                world.drained(&what, CAP).await;
                world.check_calls(&what);
            }));
        }
    }
    for world in worlds {
        world.await.unwrap();
    }
}

/// Callers go away at any moment, also while a call about them is on its
/// way: no slot stays behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn callers_who_go_away_leave_no_slot() {
    let world = World::apart(3, ms(10), config());
    world.fleet(3);
    world.all_on().await;
    let tenant = Uuid::new_v4();
    let mut gone = Vec::new();
    for i in 0..600u64 {
        let caller = world.caller(i as usize % 3);
        gone.push(tokio::spawn(async move {
            // One in four stays until it is served.
            let patience = if i % 4 == 0 {
                ms(20_000)
            } else {
                ms(i * 7 % 60)
            };
            let request = AdmitRequest::new(tenant, MODEL, 0).model_cap(CAP);
            let served = tokio::time::timeout(patience, caller.admit(request)).await;
            if let Ok(slot) = served {
                tokio::time::sleep(ms(1)).await;
                drop(slot);
            }
        }));
        if i % 6 == 0 {
            tokio::time::sleep(ms(1)).await;
        }
    }
    for one in gone {
        one.await.unwrap();
    }
    world.drained("callers gone", CAP).await;
    world.check_calls("callers gone");
    let returned = |g: &Gateway| g.fs.stats().order.returned.load(Ordering::Relaxed);
    let returned: u64 = world.gateways.iter().map(returned).sum();
    assert!(returned > 0, "nobody went away in time");
    assert!(world.gateways.iter().all(|g| restarts(g) == 0));
    world.check_slots("callers gone");
}

/// What the heartbeats do: tell the cluster who takes part, and everybody
/// whether all do.
fn beats(world: &World) -> tokio::task::JoinHandle<()> {
    let cluster = world.cluster.clone();
    let gateways: Vec<FairShare> = world.gateways.iter().map(|g| g.fs.clone()).collect();
    tokio::spawn(async move {
        loop {
            let part = |fs: &FairShare| fs.stats().order.takes_part.load(Ordering::Relaxed);
            for (i, fs) in gateways.iter().enumerate() {
                let name = format!("gw-{i}");
                if part(fs) {
                    cluster.revive(&name);
                } else {
                    cluster.step_out(&name);
                }
            }
            let all = gateways.iter().all(part);
            for fs in &gateways {
                fs.set_fleet(gateways.len(), all);
            }
            tokio::time::sleep(ms(20)).await;
        }
    })
}

/// The order's script fails on one gateway, again and again: it leaves the
/// order, the others follow, everybody is served by claims, and once it is
/// mended all of them take it up again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_leaves_an_order_that_keeps_failing() {
    let config = SharedSlotsConfig {
        order_rest: ms(800),
        ..config()
    };
    let world = World::apart(3, Duration::from_micros(300), config);
    world.fleet(3);
    world.all_on().await;
    let beats = beats(&world);
    let stop = Arc::new(AtomicBool::new(false));
    let served = busy(&world, CAP, &stop);
    tokio::time::sleep(ms(100)).await;
    let stats: Vec<_> = world.gateways.iter().map(|g| g.fs.stats()).collect();
    let on = |i: usize| stats[i].order.on.load(Ordering::Relaxed);
    let left = |i: usize| stats[i].order.left.load(Ordering::Relaxed);
    assert_eq!(left(0), 0);
    let faults = Arc::new(AtomicUsize::new(0));
    let failed = faults.clone();
    world.gateways[0].network.rule(move |call| {
        if is(call, "release") {
            failed.fetch_add(1, Ordering::Relaxed);
            return Fate::ScriptFails;
        }
        Fate::Fine
    });
    until("it leaves", || left(0) == 1).await;
    assert!(!stats[0].order.takes_part.load(Ordering::Relaxed));
    until("all follow", || (0..3).all(|i| !on(i))).await;
    assert_eq!(stats[0].order_state(), OrderState::Failing);
    let calls = world.cluster.calls().acquire.load(Ordering::Relaxed);
    let before = read(&served);
    // Slots that were on offer come free after a quarter of a second.
    tokio::time::sleep(ms(500)).await;
    assert!((0..3).all(|i| !on(i)));
    let sum = |served: Vec<usize>| served.iter().sum::<usize>();
    assert!(sum(read(&served)) > sum(before) + 50, "claims serve nobody");
    assert!(world.cluster.calls().acquire.load(Ordering::Relaxed) > calls);
    // It tries again, and fails again: out for twice as long.
    until("it tries again", || left(0) == 2).await;
    until("it is out again", || !on(0)).await;
    let began = Instant::now();
    world.gateways[0].network.no_rule();
    until("it comes back", || (0..3).all(on)).await;
    assert!(began.elapsed() > ms(1300), "{:?}", began.elapsed());
    assert!(faults.load(Ordering::Relaxed) < 50, "{faults:?}");
    assert_eq!((left(1), left(2)), (0, 0));
    go_on("back", &served).await;
    stop.store(true, Ordering::Relaxed);
    beats.abort();
    world.drained("an order that keeps failing", CAP).await;
    world.check_slots("leaves");
}

/// The backend is too slow for the order and not for claims: gateways do not
/// go back and forth between the order and none, but leave it for a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_too_slow_is_left() {
    let config = SharedSlotsConfig {
        op_timeout: ms(100),
        order_rest: Duration::from_secs(60),
        ..config()
    };
    let world = World::apart(3, Duration::from_micros(300), config);
    world.fleet(3);
    world.all_on().await;
    let beats = beats(&world);
    for g in &world.gateways {
        g.network.rule(|call| match call {
            OrderCall::Reconcile { .. } | OrderCall::Seed { .. } => Fate::Fine,
            _ => Fate::AnsweredLate(ms(150)),
        });
    }
    let stop = Arc::new(AtomicBool::new(false));
    let served = busy(&world, CAP, &stop);
    let stats: Vec<_> = world.gateways.iter().map(|g| g.fs.stats()).collect();
    let left = || stats.iter().map(|s| s.order.left.load(Ordering::Relaxed));
    until("it is left", || left().sum::<u64>() > 0).await;
    let shared =
        |s: &Arc<Stats>| s.mode() == SlotMode::Shared && !s.order.on.load(Ordering::Relaxed);
    until("claims decide", || stats.iter().all(shared)).await;
    let calls = world.cluster.calls().order.load(Ordering::Relaxed);
    go_on("claims decide", &served).await;
    assert!(stats.iter().all(shared));
    assert!(world.cluster.calls().order.load(Ordering::Relaxed) <= calls + 3);
    stop.store(true, Ordering::Relaxed);
    // Slots left on offer come free with the heartbeats.
    world.drained("too slow", CAP).await;
    beats.abort();
}

/// The models set aside on all gateways, if they agree and all are in the
/// order.
fn aside(stats: &[Arc<Stats>]) -> Option<Vec<String>> {
    let on = |s: &Arc<Stats>| s.order.on.load(Ordering::Relaxed);
    let first = stats[0].order.models_aside();
    let same = |s: &Arc<Stats>| on(s) && s.order.models_aside() == first;
    stats.iter().all(same).then_some(first)
}

/// It is so, and for that long without a break. A machine busy with other
/// tests may stall for a moment, and that may be too much for the order.
async fn stays(what: &str, how_long: Duration, is_so: impl Fn() -> bool) {
    let began = Instant::now();
    let mut since = None;
    loop {
        since = is_so().then(|| since.unwrap_or_else(Instant::now));
        if since.is_some_and(|t: Instant| t.elapsed() >= how_long) {
            return;
        }
        assert!(began.elapsed() < Duration::from_secs(30), "{what}");
        tokio::time::sleep(ms(2)).await;
    }
}

fn times_aside(stats: &[Arc<Stats>]) -> u64 {
    let of = |s: &Arc<Stats>| s.order.times_set_aside.load(Ordering::Relaxed);
    stats.iter().map(of).sum()
}

/// Requests so short and so many that the backend cannot keep up with their
/// order are left to claims, by all gateways and without a moment of split
/// limits, and their model is in the order again when there are fewer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn too_many_short_requests_are_left_to_claims_until_there_are_fewer() {
    let config = SharedSlotsConfig {
        order_rest: ms(3_000),
        ..config()
    };
    const SLOTS: usize = 48;
    let world = World::apart(3, Duration::from_micros(300), config);
    // Two for each request, so it does 2,000 of them in a second at most.
    let lane = Lane(Arc::default(), Duration::from_micros(250));
    for g in &world.gateways {
        g.network.queue_in(&lane);
    }
    world.fleet(3);
    world.all_on().await;
    let beats = beats(&world);
    let stats: Vec<_> = world.gateways.iter().map(|g| g.fs.stats()).collect();
    let split = Arc::new(AtomicBool::new(false));
    let (seen, all) = (split.clone(), stats.clone());
    let watch = tokio::spawn(async move {
        loop {
            if all.iter().any(|s| s.mode() != SlotMode::Shared) {
                seen.store(true, Ordering::Relaxed);
            }
            tokio::time::sleep(ms(1)).await;
        }
    });
    let everyone = || aside(&stats).is_some_and(|models| models.is_empty());
    let set_aside = || aside(&stats).is_some_and(|models| models == [MODEL]);

    // Few of them are no reason.
    let short = Arc::new(AtomicBool::new(false));
    let few = world.load(0, Uuid::new_v4(), 1, SLOTS, ms(5), &short);
    tokio::time::sleep(ms(1_500)).await;
    assert!(few.load(Ordering::Relaxed) > 50 && everyone());

    let served: Vec<_> = (0..3)
        .map(|i| world.load(i, Uuid::new_v4(), 24, SLOTS, ms(5), &short))
        .collect();
    let sum = || read(&served).iter().sum::<usize>();
    until("the model is set aside", set_aside).await;
    let times = times_aside(&stats);
    assert!((1..=3).contains(&times), "{times}");
    tokio::time::sleep(ms(100)).await;
    // Much longer than it is aside for at first. The best part counts: other
    // tests may run beside.
    let mut best: f64 = 0.0;
    for _ in 0..10 {
        let (before, began) = (sum(), Instant::now());
        tokio::time::sleep(ms(250)).await;
        best = best.max((sum() - before) as f64 / began.elapsed().as_secs_f64());
    }
    assert!(best > 2_500.0, "claims serve {best:.0} a second");
    assert!(set_aside(), "it came back to the same load");
    let times = times_aside(&stats);

    // Fewer and longer ones: back for good.
    short.store(true, Ordering::Relaxed);
    let stop = Arc::new(AtomicBool::new(false));
    let served: Vec<_> = (0..3)
        .map(|i| world.load(i, Uuid::new_v4(), 24, SLOTS, ms(100), &stop))
        .collect();
    stays("it comes back", ms(1_500), everyone).await;
    assert!(times_aside(&stats) <= times + 3);
    go_on("back", &served).await;
    stop.store(true, Ordering::Relaxed);
    watch.abort();
    beats.abort();
    assert!(!split.load(Ordering::Relaxed), "limits were split");
    world.drained("too many short requests", SLOTS).await;
    assert!(world.most.load(Ordering::SeqCst) <= SLOTS);
    world.check_calls("too many short requests");
}

/// One model has too many short requests. Another keeps its one order: two
/// tenants of it share alike though one has two gateways to itself, which
/// they would not if each gateway decided by its own queues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_models_keep_their_order_beside_too_many_short_requests() {
    let config = SharedSlotsConfig {
        order_rest: ms(6_000),
        ..config()
    };
    let world = World::apart(3, Duration::from_micros(300), config);
    let lane = Lane(Arc::default(), Duration::from_micros(250));
    for g in &world.gateways {
        g.network.queue_in(&lane);
    }
    world.fleet(3);
    world.all_on().await;
    let beats = beats(&world);
    let stats: Vec<_> = world.gateways.iter().map(|g| g.fs.stats()).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let [one, two] = [Uuid::new_v4(), Uuid::new_v4()];
    let chat = |g, tenant| world.load_of("chat", g, tenant, 12, 6, ms(40), &stop);
    let chat = [chat(0, one), chat(1, two), chat(2, two)];
    let short = Arc::new(AtomicBool::new(false));
    let embeddings: Vec<_> = (0..3)
        .map(|g| world.load_of("embeddings", g, Uuid::new_v4(), 24, 48, ms(5), &short))
        .collect();
    let set_aside = || aside(&stats).is_some_and(|models| models == ["embeddings"]);
    until("the short ones are set aside", set_aside).await;

    tokio::time::sleep(ms(300)).await;
    let (before, short_before) = (read(&chat), read(&embeddings));
    tokio::time::sleep(ms(3_000)).await;
    assert!(set_aside(), "{:?}", aside(&stats));
    let n: Vec<usize> = read(&chat)
        .iter()
        .zip(&before)
        .map(|(a, b)| a - b)
        .collect();
    let all: usize = n.iter().sum();
    let share = n[0] as f64 / all as f64;
    assert!((0.45..=0.55).contains(&share), "{n:?}");
    // Enough of them to tell; the short ones keep the backend busy.
    assert!(all > 100, "{n:?}");
    let short_ones: usize =
        read(&embeddings).iter().sum::<usize>() - short_before.iter().sum::<usize>();
    assert!(short_ones > 3_000, "{short_ones}");

    // What dashboards are told: both models, and which one is aside.
    let known = world.gateways[0].fs.cluster_snapshot().await.unwrap();
    assert_eq!(known.set_aside, ["embeddings"]);
    let of = |model: &str| known.pools.iter().find(|p| p.model == model).unwrap();
    assert!((1..=6).contains(&of("chat").in_flight), "{:?}", of("chat"));
    assert!(of("embeddings").in_flight > 6, "{:?}", of("embeddings"));

    short.store(true, Ordering::Relaxed);
    let everyone = || aside(&stats).is_some_and(|models| models.is_empty());
    until("they come back", everyone).await;
    go_on("both", &chat).await;
    stop.store(true, Ordering::Relaxed);
    beats.abort();
    world.drained("beside short requests", 6).await;
    world.check_calls("beside short requests");
}

/// It was the backend that was slow for a while, not the requests that were
/// too many: the order comes back though there are as many as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backend_slow_for_a_while_gets_its_order_back() {
    let config = SharedSlotsConfig {
        order_rest: ms(1_500),
        ..config()
    };
    const SLOTS: usize = 48;
    let world = World::apart(3, Duration::from_micros(300), config);
    let queue = |each: Duration| {
        let lane = Lane(Arc::default(), each);
        for g in &world.gateways {
            g.network.queue_in(&lane);
        }
    };
    queue(Duration::from_micros(20));
    world.fleet(3);
    world.all_on().await;
    let beats = beats(&world);
    let stats: Vec<_> = world.gateways.iter().map(|g| g.fs.stats()).collect();
    let everyone = || aside(&stats).is_some_and(|models| models.is_empty());
    let stop = Arc::new(AtomicBool::new(false));
    let served: Vec<_> = (0..3)
        .map(|i| world.load(i, Uuid::new_v4(), 24, SLOTS, ms(60), &stop))
        .collect();
    stays("the order keeps up", ms(1_200), everyone).await;
    let before = times_aside(&stats);

    queue(ms(2));
    let set_aside = || aside(&stats).is_some_and(|models| models == [MODEL]);
    until("the model is set aside", set_aside).await;
    let times = times_aside(&stats) - before;
    assert!((1..=3).contains(&times), "{times}");
    queue(Duration::from_micros(20));
    let began = Instant::now();
    until("it comes back", everyone).await;
    assert!(began.elapsed() > ms(1_200), "{:?}", began.elapsed());
    stays("it is back", ms(1_200), everyone).await;
    go_on("back", &served).await;
    stop.store(true, Ordering::Relaxed);
    beats.abort();
    world.drained("slow for a while", SLOTS).await;
    assert!(world.most.load(Ordering::SeqCst) <= SLOTS);
}

/// A gateway alone, and one whose order is off, ask nothing of the backend
/// for a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_alone_asks_nobody() {
    for shared_order in [false, true] {
        let config = SharedSlotsConfig {
            shared_order,
            ..config()
        };
        let world = World::apart(1, ms(0), config);
        world.gateways[0].fs.set_fleet(1, shared_order);
        let stop = Arc::new(AtomicBool::new(false));
        let served = busy(&world, CAP, &stop);
        tokio::time::sleep(ms(200)).await;
        stop.store(true, Ordering::Relaxed);
        assert!(read(&served)[0] > 50);
        let calls = world.cluster.calls();
        assert_eq!(calls.order.load(Ordering::Relaxed), 0);
        assert_eq!(calls.acquire.load(Ordering::Relaxed), 0);
        assert_eq!(calls.release.load(Ordering::Relaxed), 0);
    }
}

/// Caps and weights change while requests wait on several gateways.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_change_while_requests_wait() {
    let world = World::apart(3, Duration::from_micros(300), config());
    world.fleet(3);
    world.all_on().await;
    let caps = |cap: usize| {
        for g in &world.gateways {
            g.fs.set_model_caps([(MODEL.to_string(), cap)].into());
        }
    };
    caps(2);
    let tenant = Uuid::new_v4();
    let mut waiting = Vec::new();
    for i in 0..30 {
        let caller = world.caller(i % 3);
        waiting.push(tokio::spawn(async move {
            let slot = caller.admit(AdmitRequest::new(tenant, MODEL, 0)).await;
            tokio::time::sleep(ms(400)).await;
            drop(slot);
        }));
    }
    let held = || world.held.load(Ordering::SeqCst);
    until("two run", || held() == 2).await;
    tokio::time::sleep(ms(30)).await;
    assert_eq!(held(), 2);
    // Up: those who wait have the new slots at once, not when one ends.
    let began = Instant::now();
    caps(9);
    until("nine run", || held() == 9).await;
    assert!(began.elapsed() < ms(150), "{:?}", began.elapsed());
    // Down: nobody starts until fewer run.
    caps(3);
    tokio::time::sleep(ms(420)).await;
    until("three run", || held() == 3).await;
    world.most.store(0, Ordering::SeqCst);
    tokio::time::sleep(ms(500)).await;
    assert!(world.most.load(Ordering::SeqCst) <= 3);
    caps(30);
    for one in waiting {
        one.await.unwrap();
    }
    world.drained("limits changed", 30).await;

    // A tenant's weight, changed by its next request, counts for those of
    // its requests that wait elsewhere.
    caps(5);
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let stop = Arc::new(AtomicBool::new(false));
    let weight = Arc::new(AtomicU32::new(1));
    let served = [a, b].map(|_| Arc::new(AtomicUsize::new(0)));
    for i in 0..48 {
        let (caller, stop, weight) = (world.caller(i % 3), stop.clone(), weight.clone());
        let (tenant, served) = ([a, b][i % 2], served[i % 2].clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let w = if tenant == a {
                    weight.load(Ordering::Relaxed)
                } else {
                    1
                };
                let request = AdmitRequest::new(tenant, MODEL, 1000).weight(i64::from(w));
                let Some(slot) = caller.admit(request).await else {
                    return;
                };
                tokio::time::sleep(ms(4)).await;
                served.fetch_add(1, Ordering::Relaxed);
                drop(slot);
            }
        });
    }
    let share = || async {
        let before = read(&served);
        tokio::time::sleep(ms(1000)).await;
        let now = read(&served);
        let [a, b] = [now[0] - before[0], now[1] - before[1]];
        100.0 * a as f64 / (a + b) as f64
    };
    tokio::time::sleep(ms(100)).await;
    let even = share().await;
    assert!((even - 50.0).abs() < 5.0, "{even:.0}% with equal weights");
    weight.store(4, Ordering::Relaxed);
    tokio::time::sleep(ms(100)).await;
    let more = share().await;
    assert!(
        (more - 80.0).abs() < 5.0,
        "{more:.0}% with four times the weight"
    );
    stop.store(true, Ordering::Relaxed);
    world.drained("weights changed", 5).await;
}

/// How the fleet and its backend change while a request runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Turn {
    Nothing,
    /// The first `n` gateways are live from now on.
    Fleet(usize),
    /// The backend is away, or back.
    Down(bool),
    /// It loses everything.
    Wiped,
}

/// A request of A holds the only slot for 400 ms, and many of A and of B wait
/// that hold it for 10 ms each. How many of B's go before the next of A's:
/// as many as A's long one is billed for.
async fn turns_owed(start: usize, turns: &[Turn]) -> usize {
    let world = World::apart(3, ms(0), config());
    let to = |turn: Turn| match turn {
        Turn::Nothing => {}
        Turn::Fleet(n) => world.fleet(n),
        Turn::Down(down) => world.cluster.set_failing(down),
        Turn::Wiped => world.cluster.forget(),
    };
    // Both have been in use before: they know what a slot's time costs.
    let warm = Uuid::new_v4();
    for n in [4 - start, start] {
        to(Turn::Fleet(n));
        tokio::time::sleep(ms(50)).await;
        let slots = 20;
        for _ in 0..slots {
            let request = AdmitRequest::new(warm, MODEL, 1000).model_cap(1);
            let slot = world.admit(0, request).await;
            tokio::time::sleep(ms(10)).await;
            drop(slot);
        }
    }
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let request = |tenant| AdmitRequest::new(tenant, MODEL, 1000).model_cap(1);
    let long = world.admit(0, request(a)).await;
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut waiting = Vec::new();
    for i in 0..160 {
        let (caller, order) = (world.caller(0), order.clone());
        let request = request([a, b][i % 2]);
        waiting.push(tokio::spawn(async move {
            let slot = caller.admit(request).await;
            order.lock().unwrap().push(i % 2);
            tokio::time::sleep(ms(10)).await;
            drop(slot);
        }));
    }
    let began = Instant::now();
    for turn in turns {
        to(*turn);
        // Long enough to notice, and for the standings to be read.
        tokio::time::sleep(ms(380) / turns.len() as u32).await;
    }
    tokio::time::sleep(ms(400).saturating_sub(began.elapsed())).await;
    drop(long);
    until("both had some", || {
        let order = order.lock().unwrap();
        order.contains(&0) && order.contains(&1)
    })
    .await;
    waiting.iter().for_each(|w| w.abort());
    let order = order.lock().unwrap();
    order.iter().take_while(|who| **who == 1).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_is_billed_once_wherever_it_ends() {
    use Turn::*;
    let cases: [(usize, &[Turn]); 9] = [
        // As ever, to compare with.
        (1, &[Nothing]),
        (3, &[Nothing]),
        (1, &[Fleet(3)]),
        (3, &[Fleet(1)]),
        (1, &[Fleet(3), Fleet(1)]),
        (3, &[Fleet(1), Fleet(3)]),
        (3, &[Down(true)]),
        (3, &[Down(true), Down(false)]),
        (3, &[Wiped]),
    ];
    let cases = cases.map(|(start, turns)| {
        let owed = tokio::spawn(turns_owed(start, turns));
        (start, turns, owed)
    });
    let mut as_ever = None;
    for (start, turns, owed) in cases {
        let owed = owed.await.unwrap() as f64;
        println!("{start} {turns:?}: {owed}");
        let as_ever = *as_ever.get_or_insert(owed);
        // Billed twice it would be twice as many, and forgotten one.
        assert!(as_ever > 15.0, "{as_ever}");
        // A cluster that lost everything does not know what a slot's time
        // costs either: the long request counts for little more than one.
        let least = if turns == [Wiped] { 0.0 } else { 0.5 };
        let as_should = (as_ever * least..=as_ever * 1.6).contains(&owed);
        assert!(as_should, "{start} {turns:?}: {owed}, as ever is {as_ever}");
    }
}

/// Two tenants with as many callers, one of which is billed twenty times too
/// much up front, while the other gateways come and go, the backend fails and
/// returns, or loses everything: a bill that was forgotten or made twice
/// would show in their shares.
async fn even_through(turns: &'static [Turn], every: Duration) {
    let world = World::apart(3, Duration::from_micros(300), config());
    world.fleet(3);
    world.all_on().await;
    let stop = Arc::new(AtomicBool::new(false));
    let served = [1000, 20_000].map(|cost| {
        let (served, tenant) = (Arc::new(AtomicUsize::new(0)), Uuid::new_v4());
        for _ in 0..20 {
            let (caller, stop, served) = (world.caller(0), stop.clone(), served.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    // A cost of its own again, by which its bill is known.
                    let cost = cost + caller.cost.fetch_add(1, Ordering::Relaxed) % 4000;
                    let request = AdmitRequest::new(tenant, MODEL, cost).model_cap(CAP);
                    let Some(slot) = caller.admit(request).await else {
                        return;
                    };
                    tokio::time::sleep(ms(10)).await;
                    served.fetch_add(1, Ordering::Relaxed);
                    drop(slot);
                }
            });
        }
        served
    });
    tokio::time::sleep(ms(300)).await;
    for turn in turns {
        match *turn {
            Turn::Nothing => {}
            Turn::Fleet(n) => world.fleet(n),
            Turn::Down(down) => world.cluster.set_failing(down),
            Turn::Wiped => world.cluster.forget(),
        }
        tokio::time::sleep(every).await;
    }
    let [a, b] = [read(&served)[0], read(&served)[1]];
    let share = 100.0 * a as f64 / (a + b) as f64;
    let most = world.most.load(Ordering::SeqCst);
    println!("{turns:?}: {share:.1}% of {}, {most} slots", a + b);
    assert!(
        (share - 50.0).abs() <= 3.0,
        "{turns:?}: {share:.1}% instead of 50%"
    );
    assert!(most <= CAP, "{turns:?}: {most} slots of {CAP}");
    stop.store(true, Ordering::Relaxed);
    world.fleet(3);
    world.all_on().await;
    world.drained("turns", CAP).await;
    world.check_calls("turns");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shares_stay_even_through_every_turn() {
    use Turn::*;
    let cases: [(&[Turn], Duration); 4] = [
        (
            &[Fleet(1), Fleet(3), Fleet(1), Fleet(3), Fleet(1), Fleet(3)],
            ms(1000),
        ),
        (
            &[Fleet(1), Fleet(3), Fleet(1), Fleet(3), Fleet(1), Fleet(3)],
            ms(150),
        ),
        (
            &[Down(true), Down(false), Down(true), Down(false)],
            ms(1000),
        ),
        (&[Wiped, Nothing, Wiped, Nothing], ms(500)),
    ];
    let cases = cases.map(|(turns, every)| tokio::spawn(even_through(turns, every)));
    for case in cases {
        case.await.unwrap();
    }
}

/// Each gateway reads how things stand, to go on from there without the
/// order. With many waiting it does so some at a time and less often, since
/// Redis does nothing else meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standings_of_many_are_read_in_parts() {
    let world = World::apart(2, ms(0), config());
    world.fleet(2);
    world.all_on().await;
    let ask = |n: u128| {
        let request = AdmitRequest::new(Uuid::from_u128(n), MODEL, 1);
        request.key(Uuid::from_u128(n), 1).model_cap(1)
    };
    let running = world.admit(0, ask(1)).await.unwrap();
    let waiting: Vec<_> = (1..=400)
        .map(|n| {
            let (caller, request) = (world.caller(0), ask(n));
            tokio::spawn(async move { caller.admit(request).await })
        })
        .collect();
    let read = &world.gateways[0].network.read;
    until("everybody's standing was read", || {
        let read = read.lock().unwrap();
        read.iter().rev().take(8).sum::<usize>() == 800
    })
    .await;
    read.lock().unwrap().clear();
    tokio::time::sleep(ms(4_500)).await;
    let read = read.lock().unwrap().clone();
    assert!(read.iter().all(|ids| *ids <= 100), "{read:?}");
    let ids: usize = read.iter().sum();
    assert!((800..=1_600).contains(&ids), "{read:?}");
    waiting.iter().for_each(|task| task.abort());
    drop(running);
}
