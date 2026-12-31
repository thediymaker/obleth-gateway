//! What the shared order costs: slot time used, requests per second and
//! waits, beside those of the replicas that each decide by themselves. Both
//! are measured in turn within one run, on three gateways.
//!
//! ```text
//! OBLETH_TEST_REDIS_URL=redis://127.0.0.1:6379/ cargo test --release -p obleth-redis \
//!     --test order_speed -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `OBLETH_TEST_SPEED_ROUNDS` (3) and `OBLETH_TEST_SPEED_SECS` (3) say how
//! often and how long, `OBLETH_TEST_SPEED_PLACE` and `OBLETH_TEST_SPEED_LOAD`
//! pick some by a part of their name. A network trip is made up on both ways of each call
//! and on the way of each message, besides what the real one takes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::{OrderAnswer, OrderUsage};
use obleth_fairshare::shared::*;
use obleth_fairshare::view::{PeerViews, ReplicaView};
use obleth_fairshare::{AdmitRequest, FairShare, PoolHoldings, StaticCapacity};
use obleth_redis::{RedisSlots, RedisStore, SlotKeys};
use uuid::Uuid;

#[path = "../../obleth-fairshare/tests/common/network.rs"]
#[allow(dead_code)]
mod network;
use network::{Network, Sent};

const GATEWAYS: usize = 3;
const ALGORITHM: FairshareAlgorithm = FairshareAlgorithm::Hierarchical;
const TTL: Duration = Duration::from_secs(5);

fn setting(name: &str, default: u64) -> u64 {
    let set = std::env::var(name).ok();
    set.and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[derive(Clone, Copy)]
enum Backend {
    Memory,
    Redis,
}

struct Fleet {
    gateways: Vec<FairShare>,
    calls: Vec<Network>,
    sent: Vec<Sent>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    drop: Option<(RedisStore, SlotKeys)>,
}

impl Fleet {
    async fn start(on: Backend, trip: Duration, ordered: bool) -> Fleet {
        let usual = SharedSlotsConfig::default();
        let config = SharedSlotsConfig {
            shared_order: ordered,
            order_calls: setting("OBLETH_TEST_SPEED_CALLS", usual.order_calls as u64) as usize,
            ..usual
        };
        let mut fleet = Fleet {
            gateways: Vec::new(),
            calls: Vec::new(),
            sent: Vec::new(),
            tasks: Vec::new(),
            drop: None,
        };
        let memory = InMemoryCluster::new();
        let mut beats = Vec::new();
        let keys = SlotKeys::with_prefix(&format!("obleth:test:{}", Uuid::new_v4()));
        let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap_or_default();
        for i in 0..GATEWAYS {
            let name = format!("gw-{i}");
            let fs = FairShare::start(Arc::new(StaticCapacity::new(4096)), ALGORITHM, 32);
            let store = match on {
                Backend::Memory => None,
                Backend::Redis => Some(RedisStore::connect(&url).await.expect("connect")),
            };
            let backend: Arc<dyn SharedSlots> = match &store {
                None => Arc::new(memory.gateway(&name)),
                Some(store) => {
                    let slots = RedisSlots::with_keys(store.clone(), name.as_str(), keys.clone());
                    Arc::new(slots)
                }
            };
            let (network, sent) = Network::new(backend, trip).recording();
            fleet.sent.push(sent);
            // Everybody is told after a trip.
            let (way, woken) = (network.clone(), fs.clone());
            let wake = move |pool: Option<&str>| {
                let (way, woken, pool) = (way.clone(), woken.clone(), pool.map(str::to_string));
                tokio::spawn(async move {
                    way.way().await;
                    match pool {
                        Some(pool) => woken.wake(&pool),
                        None => woken.wake_all(),
                    }
                });
            };
            let (way, poked) = (network.clone(), fs.clone());
            let poke = move |turn: Option<u64>| {
                let (way, poked) = (way.clone(), poked.clone());
                tokio::spawn(async move {
                    way.way().await;
                    poked.poke_for(turn);
                });
            };
            let listening = fs.clone();
            match store {
                None => {
                    memory.subscribe_with(wake);
                    if ordered {
                        memory.join_order_with(&name, ALGORITHM, move |turn| poke(Some(turn)));
                        fs.set_poke_listening(true);
                    }
                }
                Some(store) => {
                    let (s, k) = (store.clone(), keys.clone());
                    fleet.tasks.push(tokio::spawn(async move {
                        let wake = move |pool: String| wake(Some(&pool));
                        s.run_slot_release_listener(&k, wake, |_| {}).await;
                    }));
                    let (s, k, n) = (store.clone(), keys.clone(), name.clone());
                    if ordered {
                        fleet.tasks.push(tokio::spawn(async move {
                            let heard = move |hears| listening.set_poke_listening(hears);
                            s.run_poke_listener(&k, &n, poke, heard).await;
                        }));
                    }
                    let (s, k, n) = (store.clone(), keys.clone(), name.clone());
                    let (heard, stats) = (fs.clone(), fs.stats());
                    let beat = move || {
                        let (s, k, n) = (s.clone(), k.clone(), n.clone());
                        let part = ordered && stats.order.takes_part.load(Ordering::Relaxed);
                        async move {
                            if part {
                                let beat = s.slot_order_heartbeat(&k, &n, ALGORITHM, TTL);
                                return beat.await.map(|live| (live.live, live.ordered));
                            }
                            if ordered {
                                s.slot_order_step_out(&k, &n).await?;
                            }
                            let live = s.replica_heartbeat_in(&k, &n, TTL).await?;
                            Ok((live, false))
                        }
                    };
                    beat().await.map(|_| ()).expect("a heartbeat");
                    let stats = fs.stats();
                    beats.push(async move {
                        loop {
                            match beat().await {
                                Ok((live, ordered)) => heard.set_fleet(live, ordered),
                                Err(e) => println!("  no heartbeat: {e}"),
                            }
                            // Those who leave the order say so at once.
                            let changed = stats.order.changed.notified();
                            let _ = tokio::time::timeout(TTL / 3, changed).await;
                        }
                    });
                    fleet.drop = Some((store, keys.clone()));
                }
            }
            fs.enable_shared_slots(Arc::new(network.clone()), config.clone());
            fleet.gateways.push(fs);
            fleet.calls.push(network);
        }
        for beat in beats {
            // Everybody is there: each hears of all.
            fleet.tasks.push(tokio::spawn(beat));
        }
        if matches!(on, Backend::Memory) {
            for fs in &fleet.gateways {
                fs.set_fleet(GATEWAYS, ordered);
            }
        }
        for fs in &fleet.gateways {
            let stats = fs.stats();
            while stats.mode() != SlotMode::Shared
                || stats.order.on.load(Ordering::Relaxed) != ordered
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        // Its subscriptions stand.
        tokio::time::sleep(Duration::from_millis(100)).await;
        fleet
    }

    async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some((store, keys)) = self.drop {
            for i in 0..GATEWAYS {
                let name = format!("gw-{i}");
                let _ = store.slot_order_deregister(&keys, &name, ALGORITHM).await;
            }
        }
    }
}

/// How long the scripts of this Redis have run so far, in seconds.
async fn scripts(on: Backend) -> f64 {
    if matches!(on, Backend::Memory) {
        return 0.0;
    }
    let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap_or_default();
    let client = redis::Client::open(url).expect("a Redis URL");
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let mut info = redis::cmd("INFO");
    let info: String = info
        .arg("commandstats")
        .query_async(&mut conn)
        .await
        .unwrap();
    let line = info.lines().find(|l| l.starts_with("cmdstat_evalsha:"));
    let us = line.and_then(|l| l.split("usec=").nth(1)?.split(',').next()?.parse().ok());
    us.unwrap_or(0.0) / 1e6
}

/// `loops` callers of each of `tenants` on every gateway.
#[derive(Clone, Copy)]
struct Load {
    name: &'static str,
    tenants: usize,
    loops: usize,
    pools: usize,
    cap: usize,
    /// How long requests run, in ms: from the first to the second, evenly.
    hold: [u64; 2],
}

/// How many slots are in use, added up over time.
#[derive(Clone)]
struct Meter(Arc<Mutex<(f64, f64, Instant)>>);

impl Meter {
    fn new() -> Self {
        Meter(Arc::new(Mutex::new((0.0, 0.0, Instant::now()))))
    }

    /// `n` more are in use from now on; slots times seconds until now.
    fn add(&self, n: f64) -> f64 {
        let mut meter = self.0.lock().unwrap();
        let (used, in_use, since) = *meter;
        let now = Instant::now();
        let used = used + in_use * (now - since).as_secs_f64();
        *meter = (used, in_use + n, now);
        used
    }
}

/// One slot in use for as long as this lives.
struct InUse(Meter);

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.add(-1.0);
    }
}

#[derive(Default, Clone, Copy)]
struct Got {
    /// Slot time in use, in percent.
    used: f64,
    /// How long a slot stands empty from one request to the next, in ms.
    gap: f64,
    per_sec: f64,
    wait: f64,
    longest: f64,
    calls: f64,
    /// Ended requests and arrivals in a call of the order, and how many calls
    /// had neither, in percent.
    in_call: [f64; 3],
    /// How long Redis' scripts took of the time, in percent.
    busy: f64,
    /// The largest share of a tenant over the smallest.
    spread: f64,
    /// Whether everybody was still in the order, or out of it, at the end.
    stayed: bool,
}

async fn run(on: Backend, trip: Duration, load: Load, ordered: bool) -> Got {
    let secs = setting("OBLETH_TEST_SPEED_SECS", 3) as f64;
    let fleet = Fleet::start(on, trip, ordered).await;
    let stop = Arc::new(AtomicBool::new(false));
    let counting = Arc::new(AtomicBool::new(false));
    let waits: Arc<Mutex<Vec<f64>>> = Arc::default();
    let tenants: Vec<Uuid> = (0..load.tenants).map(|_| Uuid::new_v4()).collect();
    let meter = Meter::new();
    let slot_us: Arc<Vec<AtomicU64>> =
        Arc::new(tenants.iter().map(|_| AtomicU64::new(0)).collect());
    let models: Arc<Vec<String>> = Arc::new((0..load.pools).map(|i| format!("m{i}")).collect());
    let mut callers = Vec::new();
    for fs in &fleet.gateways {
        for (t, tenant) in tenants.iter().copied().enumerate() {
            for l in 0..load.loops {
                let (fs, stop, counting) = (fs.clone(), stop.clone(), counting.clone());
                let (waits, slot_us, models) = (waits.clone(), slot_us.clone(), models.clone());
                let meter = meter.clone();
                let mut dice = (callers.len() as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                callers.push(tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        dice = dice.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let [from, to] = load.hold;
                        let hold = from * 1000 + (dice >> 33) % ((to - from) * 1000 + 1);
                        let asked = Instant::now();
                        let request = AdmitRequest::new(tenant, &*models[l % models.len()], 1000)
                            .model_cap(load.cap)
                            .key(tenant, 1);
                        let Some(admitted) = fs.admit(request).await else {
                            return;
                        };
                        meter.add(1.0);
                        let (in_use, began) = (InUse(meter.clone()), Instant::now());
                        tokio::time::sleep(Duration::from_micros(hold)).await;
                        drop(in_use);
                        if counting.load(Ordering::Relaxed) {
                            let us = began.elapsed().as_micros() as u64;
                            slot_us[t].fetch_add(us, Ordering::Relaxed);
                            let wait = (began - asked).as_secs_f64() * 1000.0;
                            waits.lock().unwrap().push(wait);
                        }
                        drop(admitted);
                    }
                }));
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    let calls = || fleet.calls.iter().map(|n| n.all()).sum::<usize>();
    let (before, busy) = (calls(), scripts(on).await);
    let used = meter.add(0.0);
    for sent in &fleet.sent {
        sent.lock().unwrap().clear();
    }
    counting.store(true, Ordering::Relaxed);
    let began = Instant::now();
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    counting.store(false, Ordering::Relaxed);
    let used = meter.add(0.0) - used;
    let took = began.elapsed().as_secs_f64();
    let on_still = |fs: &FairShare| fs.stats().order.on.load(Ordering::Relaxed) == ordered;
    let stayed = fleet.gateways.iter().all(on_still);
    let (sent, busy) = (calls() - before, scripts(on).await - busy);
    let (mut turns, mut in_call) = (0.0, [0.0; 3]);
    for sent in &fleet.sent {
        for (_, call) in std::mem::take(&mut *sent.lock().unwrap()) {
            let (ended, arrived) = (call.ended().len(), call.arrived().len());
            turns += 1.0;
            in_call[0] += ended as f64;
            in_call[1] += arrived as f64;
            in_call[2] += if ended + arrived == 0 { 100.0 } else { 0.0 };
        }
    }
    stop.store(true, Ordering::Relaxed);
    for caller in &callers {
        caller.abort();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    fleet.stop().await;
    let mut waits = std::mem::take(&mut *waits.lock().unwrap());
    waits.sort_by(f64::total_cmp);
    let each: Vec<f64> = slot_us
        .iter()
        .map(|us| us.load(Ordering::Relaxed) as f64 / 1e6)
        .collect();
    let min = each.iter().copied().fold(f64::MAX, f64::min);
    let all = took * (load.cap * load.pools) as f64;
    Got {
        used: 100.0 * used / all,
        gap: 1000.0 * (all - used) / waits.len().max(1) as f64,
        per_sec: waits.len() as f64 / took,
        wait: waits.iter().sum::<f64>() / waits.len().max(1) as f64,
        longest: waits.last().copied().unwrap_or_default(),
        calls: sent as f64 / waits.len().max(1) as f64,
        in_call: in_call.map(|n: f64| n / f64::max(turns, 1.0)),
        busy: 100.0 * busy / took,
        stayed,
        spread: each.iter().copied().fold(0.0, f64::max) / min.max(1e-9),
    }
}

fn median(of: &[Got], what: fn(&Got) -> f64) -> f64 {
    let mut all: Vec<f64> = of.iter().map(what).collect();
    all.sort_by(f64::total_cmp);
    all[all.len() / 2]
}

async fn compare(loads: &[Load]) {
    let rounds = setting("OBLETH_TEST_SPEED_ROUNDS", 3);
    let us = Duration::from_micros;
    let mut places = vec![
        ("in memory, 0.25 ms", Backend::Memory, us(250)),
        ("in memory, 1 ms", Backend::Memory, us(1000)),
    ];
    if std::env::var("OBLETH_TEST_REDIS_URL").is_ok() {
        places.push(("Redis beside it", Backend::Redis, us(0)));
        places.push(("Redis, 0.25 ms more", Backend::Redis, us(250)));
        places.push(("Redis, 1 ms more", Backend::Redis, us(1000)));
    }
    let only = |name: &str| std::env::var(name).unwrap_or_default();
    places.retain(|p| p.0.contains(&only("OBLETH_TEST_SPEED_PLACE")));
    for load in loads {
        if !load.name.contains(&only("OBLETH_TEST_SPEED_LOAD")) {
            continue;
        }
        println!("\n{}", load.name);
        for (place, on, trip) in &places {
            let mut got = [Vec::new(), Vec::new()];
            for round in 0..rounds * 2 {
                // Alternating, and the other one first in the next round.
                let ordered = (round + round / 2) % 2 == 1;
                got[usize::from(ordered)].push(run(*on, *trip, *load, ordered).await);
            }
            for (who, got) in [("each  ", &got[0]), ("shared", &got[1])] {
                let used: Vec<String> = got.iter().map(|g| format!("{:.2}", g.used)).collect();
                println!(
                    "  {place:20} {who} | used {:5.2}% ({}) | gap {:5.2} ms | {:7.0}/s | wait {:6.1} ms, \
                     longest {:6.0} | calls per request {:.2} \
                     ({:.1} ended, {:.1} arrive, {:.0}% neither) | Redis busy {:3.0}% | most/least {:.2}{}",
                    median(got, |g| g.used),
                    used.join(" "),
                    median(got, |g| g.gap),
                    median(got, |g| g.per_sec),
                    median(got, |g| g.wait),
                    median(got, |g| g.longest),
                    median(got, |g| g.calls),
                    median(got, |g| g.in_call[0]),
                    median(got, |g| g.in_call[1]),
                    median(got, |g| g.in_call[2]),
                    median(got, |g| g.busy),
                    median(got, |g| g.spread),
                    if got.iter().all(|g| g.stayed) { "" } else { " | LEFT" },
                );
            }
        }
    }
}

const fn load(name: &'static str, tenants: usize, loops: usize, cap: usize, ms: u64) -> Load {
    Load {
        name,
        tenants,
        loops,
        pools: 1,
        cap,
        hold: [ms, ms],
    }
}

/// One tenant's callers on one gateway: the gateway, 0 for A and 1 for B,
/// how many, the tenant's weight and what each request is estimated to cost.
type Callers = (usize, usize, usize, i64, u32);

/// A's share of the slot time, and how much of it was used, both in percent.
async fn share_of_a(fleet: &[FairShare], callers: &[Callers]) -> [f64; 2] {
    const CAP: usize = 12;
    let secs = setting("OBLETH_TEST_SPEED_SECS", 3) as f64;
    let stop = Arc::new(AtomicBool::new(false));
    let counting = Arc::new(AtomicBool::new(false));
    let tenants = [Uuid::new_v4(), Uuid::new_v4()];
    let slot_us: Arc<[AtomicU64; 2]> = Arc::default();
    for (gateway, who, loops, weight, cost) in callers.iter().copied() {
        for _ in 0..loops {
            let fs = fleet[gateway % fleet.len()].clone();
            let (stop, counting, slot_us) = (stop.clone(), counting.clone(), slot_us.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let request = AdmitRequest::new(tenants[who], "m", cost).model_cap(CAP);
                    let request = request.weight(weight).key(tenants[who], 1);
                    let Some(admitted) = fs.admit(request).await else {
                        return;
                    };
                    let began = Instant::now();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if counting.load(Ordering::Relaxed) {
                        let us = began.elapsed().as_micros() as u64;
                        slot_us[who].fetch_add(us, Ordering::Relaxed);
                    }
                    drop(admitted);
                }
            });
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    counting.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
    counting.store(false, Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    let [a, b] = [0, 1].map(|who| slot_us[who].load(Ordering::Relaxed) as f64 / 1e6);
    [100.0 * a / (a + b), 100.0 * (a + b) / (secs * CAP as f64)]
}

/// Three gateways with one order over a real Redis: even shares, also after
/// Redis has lost everything, and no slot left in the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fleet_shares_one_order_over_redis() {
    let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
        return;
    };
    let fleet = Fleet::start(Backend::Redis, Duration::ZERO, true).await;
    let keys = fleet.drop.as_ref().expect("on Redis").1.clone();
    let client = redis::Client::open(url).expect("a Redis URL");
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let callers = [
        (0, 0, 30, 1, 1000),
        (1, 0, 30, 1, 1000),
        (2, 1, 12, 1, 1000),
    ];
    let [before, _] = share_of_a(&fleet.gateways, &callers).await;

    let all = format!("{}*", keys.order_prefix);
    let names = redis::cmd("KEYS").arg(all).query_async(&mut conn).await;
    let names: Vec<String> = names.unwrap();
    assert!(names.len() > 3, "{names:?}");
    let _: i64 = redis::cmd("DEL")
        .arg(names)
        .query_async(&mut conn)
        .await
        .unwrap();
    let on = |fs: &FairShare| fs.stats().order.on.load(Ordering::Relaxed);
    let since = Instant::now();
    let [after, _] = share_of_a(&fleet.gateways, &callers).await;
    while !fleet.gateways.iter().all(on) {
        assert!(since.elapsed() < TTL * 3, "the order did not come back");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let [again, _] = share_of_a(&fleet.gateways, &callers).await;
    for share in [before, again] {
        assert!((share - 50.0).abs() <= 4.0, "{share:.1}% instead of 50%");
    }
    println!("A {before:.1}%, Redis emptied {after:.1}%, {again:.1}%");

    let left = Instant::now();
    loop {
        let mut counts = redis::cmd("HVALS");
        counts.arg(&keys.totals);
        let counts: Vec<i64> = counts.query_async(&mut conn).await.unwrap();
        if counts.iter().all(|n| *n == 0) {
            break;
        }
        assert!(left.elapsed() < TTL * 2, "slots left: {counts:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fleet.stop().await;
}

/// The scenarios of `shared_order.rs` over a real Redis.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, about four minutes"]
async fn shares() {
    let scenarios: [(&str, &[Callers]); 9] = [
        (
            "a  A 60 on one gateway, B 60 on all three",
            &[
                (0, 0, 60, 1, 1000),
                (0, 1, 20, 1, 1000),
                (1, 1, 20, 1, 1000),
                (2, 1, 20, 1, 1000),
            ],
        ),
        (
            "b  A 60 on one, B 12 on another",
            &[(0, 0, 60, 1, 1000), (1, 1, 12, 1, 1000)],
        ),
        (
            "c  weights 3:1, A on one gateway, B on the others",
            &[
                (0, 0, 60, 3, 1000),
                (1, 1, 30, 1, 1000),
                (2, 1, 30, 1, 1000),
            ],
        ),
        (
            "d  A 120 on one, B 1 on another",
            &[(0, 0, 120, 1, 1000), (1, 1, 1, 1, 1000)],
        ),
        (
            "e  A 120 on all three, B 1 on one",
            &[
                (0, 0, 40, 1, 1000),
                (1, 0, 40, 1, 1000),
                (2, 0, 40, 1, 1000),
                (1, 1, 1, 1, 1000),
            ],
        ),
        (
            "f  A 120 on two, B 12 on the third",
            &[
                (0, 0, 60, 1, 1000),
                (1, 0, 60, 1, 1000),
                (2, 1, 12, 1, 1000),
            ],
        ),
        (
            "g  A bills 20 times too much up front",
            &[(0, 0, 60, 1, 20_000), (0, 1, 60, 1, 1000)],
        ),
        (
            "h  A 120, B 1 that bills 20 times too much",
            &[(0, 0, 120, 1, 1000), (0, 1, 1, 1, 20_000)],
        ),
        ("i  A 120, B 1", &[(0, 0, 120, 1, 1000), (0, 1, 1, 1, 1000)]),
    ];
    for (name, callers) in scenarios {
        let alone = FairShare::start(Arc::new(StaticCapacity::new(4096)), ALGORITHM, 32);
        let one = share_of_a(&[alone], callers).await;
        let mut line = format!("{name:50} one {:4.1}% {:3.0}%", one[0], one[1]);
        for ordered in [false, true] {
            let us = setting("OBLETH_TEST_SPEED_TRIP_US", 250);
            let fleet = Fleet::start(Backend::Redis, Duration::from_micros(us), ordered).await;
            let [share, used] = share_of_a(&fleet.gateways, callers).await;
            fleet.stop().await;
            let who = if ordered { "shared" } else { "each" };
            line += &format!(" | {who} {share:4.1}% {used:3.0}%");
        }
        println!("{line}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, about four minutes"]
async fn slot_time() {
    compare(&[
        load("4 tenants, 12 slots of 20 ms", 4, 5, 12, 20),
        load("4 tenants, 12 slots of 100 ms", 4, 5, 12, 100),
        load("20 tenants, 64 slots of 100 ms", 20, 4, 64, 100),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, about four minutes"]
async fn short_requests() {
    let many = load("20 tenants, 4 pools of 64 slots of 2 ms", 20, 16, 64, 2);
    compare(&[
        load("4 tenants, 64 slots of 5 ms, seldom full", 4, 4, 64, 5),
        load("20 tenants, 64 slots of 5 ms", 20, 4, 64, 5),
        Load { pools: 4, ..many },
    ])
    .await;
}

/// What the gateway is for: twenty tenants on three gateways who chat or
/// have texts embedded, with somebody waiting and with nobody. Of requests
/// that long a few seconds see few end: `OBLETH_TEST_SPEED_SECS=10`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, about four minutes"]
async fn usual_loads() {
    let of = |name, loops, cap, from, to| Load {
        hold: [from, to],
        ..load(name, 20, loops, cap, 0)
    };
    compare(&[
        of("chat, 64 slots of 1 to 5 s", 3, 64, 1_000, 5_000),
        of("chat, 256 slots of 1 to 5 s", 8, 256, 1_000, 5_000),
        of("embeddings, 64 slots of 30 to 50 ms", 3, 64, 30, 50),
        of("embeddings, 256 slots of 30 to 50 ms", 8, 256, 30, 50),
        of(
            "room, 60 callers for 80 slots of 1 to 5 s",
            1,
            80,
            1_000,
            5_000,
        ),
        of(
            "room, 60 callers for 80 slots of 30 to 50 ms",
            1,
            80,
            30,
            50,
        ),
    ])
    .await;
}

/// Requests get too short and too many for the order, and long again: how
/// many are served in each tenth of a second, and who decides. The gateways
/// go over to claims together and come back, with no limits split between.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, about forty seconds"]
async fn hand_over() {
    const CAP: usize = 64;
    if std::env::var("OBLETH_TEST_REDIS_URL").is_err() {
        return;
    }
    let trip = Duration::from_micros(setting("OBLETH_TEST_SPEED_TRIP", 0));
    let fleet = Fleet::start(Backend::Redis, trip, true).await;
    let hold_us = Arc::new(AtomicU64::new(100_000));
    let (served, held) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let most = Arc::new(AtomicU64::new(0));
    for fs in &fleet.gateways {
        for i in 0..80u128 {
            let (fs, hold_us, tenant) = (fs.clone(), hold_us.clone(), Uuid::from_u128(1 + i % 20));
            let (served, held, most) = (served.clone(), held.clone(), most.clone());
            tokio::spawn(async move {
                loop {
                    let request = AdmitRequest::new(tenant, "m", 1000).model_cap(CAP);
                    let Some(admitted) = fs.admit(request).await else {
                        return;
                    };
                    most.fetch_max(held.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let us = hold_us.load(Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_micros(us)).await;
                    held.fetch_sub(1, Ordering::SeqCst);
                    served.fetch_add(1, Ordering::Relaxed);
                    drop(admitted);
                }
            });
        }
    }
    let began = Instant::now();
    let mut line = String::new();
    let mut last = (0, String::new());
    for tenth in 0..400 {
        if tenth == 20 {
            hold_us.store(5_000, Ordering::Relaxed);
        }
        if tenth == 140 {
            hold_us.store(100_000, Ordering::Relaxed);
        }
        let due = began + Duration::from_millis(100 * (tenth + 1));
        let mut modes = String::new();
        while Instant::now() < due {
            tokio::time::sleep(Duration::from_millis(2)).await;
            for fs in &fleet.gateways {
                let stats = fs.stats();
                let mode = match (stats.mode(), stats.order.on.load(Ordering::Relaxed)) {
                    (SlotMode::Shared, true) => 'o',
                    (SlotMode::Shared, false) => 'c',
                    _ => 'S',
                };
                if !modes.contains(mode) {
                    modes.push(mode);
                }
            }
        }
        let n = served.load(Ordering::Relaxed);
        if modes != last.1 && !line.is_empty() {
            println!("  {}: {line}", last.1);
            line.clear();
        }
        line += &format!("{} ", n - last.0);
        last = (n, modes);
    }
    println!("  {}: {line}", last.1);
    let left = fleet.gateways.iter();
    let left = left.map(|fs| fs.stats().order.times_set_aside.load(Ordering::Relaxed));
    println!(
        "  o: the order decides, c: claims, S: split limits. Set aside {:?} times, at most {} of {CAP} slots",
        left.collect::<Vec<_>>(),
        most.load(Ordering::SeqCst)
    );
    fleet.stop().await;
}

/// Counts the time spent in `backend`.
struct Timed {
    backend: Arc<dyn SharedSlots>,
    ns: Arc<AtomicU64>,
}

impl Timed {
    fn time<T>(&self, ask: impl FnOnce(&dyn SharedSlots) -> T) -> T {
        let began = Instant::now();
        let answer = ask(&*self.backend);
        let ns = began.elapsed().as_nanos() as u64;
        self.ns.fetch_add(ns, Ordering::Relaxed);
        answer
    }
}

impl SharedSlots for Timed {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)> {
        self.time(|b| b.acquire(claim))
    }
    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts> {
        self.time(|b| b.release(slot))
    }
    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)> {
        self.time(|b| b.hold(slot, hold))
    }
    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome> {
        self.time(|b| b.reconcile(holdings))
    }
    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)> {
        self.time(|b| b.totals(pools))
    }
    fn publish_view(&self, view: ReplicaView, ttl: Duration) -> SlotFuture<()> {
        self.time(|b| b.publish_view(view, ttl))
    }
    fn peer_views(&self) -> SlotFuture<PeerViews> {
        self.time(|b| b.peer_views())
    }
    fn order(&self, by: OrderBy, call: OrderCall) -> OrderFuture<OrderAnswer> {
        self.time(|b| b.order(by, call))
    }
    fn order_usage(
        &self,
        algorithm: FairshareAlgorithm,
        pool: String,
        tenants: Vec<Uuid>,
        keys: Vec<Uuid>,
    ) -> OrderFuture<OrderUsage> {
        self.time(|b| b.order_usage(algorithm, pool, tenants, keys))
    }
}

/// How many requests a second one gateway's scheduler admits on one thread,
/// with callers that hold their slot for no time, and what each costs apart
/// from the backend.
async fn throughput(
    tenants: usize,
    loops: usize,
    cap: usize,
    replicas: usize,
    ordered: bool,
) -> [f64; 2] {
    let cluster = InMemoryCluster::new();
    let config = SharedSlotsConfig {
        shared_order: ordered,
        ..SharedSlotsConfig::default()
    };
    let fs = FairShare::start(Arc::new(StaticCapacity::new(4096)), ALGORITHM, 32);
    let ns = Arc::new(AtomicU64::new(0));
    let backend = Timed {
        backend: Arc::new(cluster.gateway("gw")),
        ns: ns.clone(),
    };
    fs.enable_shared_slots(Arc::new(backend), config);
    cluster.subscribe(&fs);
    if ordered {
        cluster.join_order("gw", ALGORITHM, &fs);
    }
    fs.set_fleet(replicas, ordered);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let on = fs.stats().order.on.load(Ordering::Relaxed);
    assert_eq!(on, ordered && replicas > 1);
    let admitted = Arc::new(AtomicU64::new(0));
    for tenant in (0..tenants).map(|_| Uuid::new_v4()) {
        for _ in 0..loops {
            let (fs, admitted) = (fs.clone(), admitted.clone());
            tokio::spawn(async move {
                loop {
                    let request = AdmitRequest::new(tenant, "m", 1000);
                    let request = request.model_cap(cap).key(tenant, 1);
                    let Some(slot) = fs.admit(request).await else {
                        return;
                    };
                    admitted.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                    drop(slot);
                }
            });
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let read = || (admitted.load(Ordering::Relaxed), ns.load(Ordering::Relaxed));
    let (before, began) = (read(), Instant::now());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (after, took) = (read(), began.elapsed());
    let n = (after.0 - before.0).max(1) as f64;
    let own = took.as_nanos() as f64 - (after.1 - before.1) as f64;
    [n / took.as_secs_f64(), own / n / 1000.0]
}

#[test]
#[ignore = "a measurement, about a minute"]
fn scheduler() {
    let rounds = setting("OBLETH_TEST_SPEED_ROUNDS", 3);
    for (name, tenants, loops, cap) in [
        ("4 tenants x 4, never full", 4, 4, 4096),
        ("20 tenants x 16, 64 slots", 20, 16, 64),
        ("200 tenants x 16, 64 slots", 200, 16, 64),
    ] {
        println!("\n{name}");
        for (who, replicas) in [("alone", 1), ("one of several", 2)] {
            let mut got = [Vec::new(), Vec::new()];
            for round in 0..rounds * 2 {
                let ordered = (round + round / 2) % 2 == 1;
                let one = tokio::runtime::Builder::new_current_thread();
                let one = { one }.enable_all().build().unwrap();
                let run = throughput(tenants, loops, cap, replicas, ordered);
                got[usize::from(ordered)].push(one.block_on(run));
            }
            for (switch, got) in ["off", "on "].iter().zip(&mut got) {
                let mut median = |i: usize| {
                    got.sort_by(|a, b| a[i].total_cmp(&b[i]));
                    got[got.len() / 2][i]
                };
                println!(
                    "  {who:15} order {switch} | {:8.0}/s | {:5.1} us each beside the backend",
                    median(0),
                    median(1)
                );
            }
        }
    }
}
