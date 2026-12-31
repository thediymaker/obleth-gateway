//! Whole gateways, as far as they are the fleet's business, on a real Redis:
//! scheduler, heartbeat and listeners wired as in `main`, each on a runtime
//! of its own so that one can die. They come and go, run different releases
//! and settings, and lose Redis, while requests keep coming. Skipped unless
//! `OBLETH_TEST_REDIS_URL` is set.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use obleth_config::config::RedisTimeouts;
use obleth_config::{FairshareAlgorithm, SessionAffinityConfig};
use obleth_fairshare::cluster::{OrderCaller, OrderConfig, OrderEnd, OrderRelease, OrderWaiter};
use obleth_fairshare::shared::{AcquireOutcome, SharedSlots, SlotClaim, SlotDenial};
use obleth_fairshare::{AdmitRequest, FairShare, SharedSlotsConfig, StaticCapacity, Stats};
use obleth_redis::{RedisStore, SlotKeys};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;
use uuid::Uuid;

use super::v2_17::OldGateway;
use super::{Fleet, ReplicaHeartbeat};

const MODEL: &str = "m";
const CAP: usize = 12;
const INTERVAL: Duration = Duration::from_millis(500);
const TTL: Duration = Duration::from_secs(3);
/// Nobody waits this long unless forgotten.
const STUCK: Duration = Duration::from_secs(20);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn redis_url() -> Option<String> {
    let url = std::env::var("OBLETH_TEST_REDIS_URL").ok();
    if url.is_none() {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
    }
    url
}

/// What a gateway runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// The scripts of v2.17.0, below a scheduler that claims slots.
    V2_17,
    /// This release with the switch off.
    Off,
    /// And on, ranking by groups or by tenants.
    On,
    OnByWeight,
}
use Kind::*;

impl Kind {
    fn algorithm(self) -> FairshareAlgorithm {
        match self {
            OnByWeight => FairshareAlgorithm::Weighted,
            _ => FairshareAlgorithm::Hierarchical,
        }
    }
    fn orders(self) -> bool {
        matches!(self, On | OnByWeight)
    }
}

enum Heart {
    Old(Box<OldGateway>, tokio::task::JoinHandle<()>),
    New(Box<ReplicaHeartbeat>),
}

struct Gateway {
    kind: Kind,
    name: String,
    fs: FairShare,
    stats: Arc<Stats>,
    heart: Mutex<Option<Heart>>,
    runtime: Mutex<Option<Runtime>>,
    /// Requests that were sent here and have not ended.
    inside: AtomicUsize,
    served: AtomicUsize,
    dead: AtomicBool,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.crash();
    }
}

impl Gateway {
    async fn start(world: &World, kind: Kind) -> Arc<Gateway> {
        static TURN: AtomicUsize = AtomicUsize::new(0);
        let name = format!("gw-{}", TURN.fetch_add(1, Relaxed));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (url, keys, id) = (world.url.clone(), world.keys.clone(), name.clone());
        let (fs, heart) = runtime
            .spawn(async move {
                let capacity = Arc::new(StaticCapacity::new(4096));
                let fs = FairShare::start(capacity, kind.algorithm(), 32);
                fs.set_session_affinity(Some(SessionAffinityConfig {
                    warm_ttl: Duration::from_secs(60),
                    hold: ms(20),
                    max_jumps: 8,
                    max_bypass: Duration::from_secs(5),
                    max_held_percent: 25,
                }));
                let config = SharedSlotsConfig {
                    reconcile_interval: INTERVAL,
                    order_rest: ms(1000),
                    // Requests are short here, and all these tests share a
                    // Redis: what is tried is the order, however slow.
                    order_yields: false,
                    ..SharedSlotsConfig::default()
                };
                let heart = if kind == V2_17 {
                    old_heart(&fs, &url, &keys, &id, config).await
                } else {
                    let fleet = Fleet {
                        redis: connect(&url).await,
                        keys,
                        instance: id,
                        interval: INTERVAL,
                        ttl: TTL,
                        order: kind.orders().then_some(kind.algorithm()),
                    };
                    let heart = ReplicaHeartbeat::start(fleet, fs.clone(), Some(config));
                    Heart::New(Box::new(heart.await.0))
                };
                (fs, heart)
            })
            .await
            .expect("a gateway");
        Arc::new(Gateway {
            kind,
            name,
            stats: fs.stats(),
            fs,
            heart: Mutex::new(Some(heart)),
            runtime: Mutex::new(Some(runtime)),
            inside: AtomicUsize::new(0),
            served: AtomicUsize::new(0),
            dead: AtomicBool::new(false),
        })
    }

    /// Nothing of it runs any more, and nobody is told.
    fn crash(&self) {
        self.dead.store(true, SeqCst);
        if let Some(runtime) = self.runtime.lock().unwrap().take() {
            runtime.shutdown_background();
        }
    }

    /// As `main` does on SIGTERM: what runs is let run, then it says goodbye.
    async fn stop(&self) {
        let empty = || self.inside.load(SeqCst) == 0;
        until(&format!("{} is drained", self.name), empty).await;
        let handle = self
            .runtime
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .handle()
            .clone();
        let heart = self.heart.lock().unwrap().take().unwrap();
        let bye = async move {
            match heart {
                Heart::New(heart) => heart.stop().await,
                Heart::Old(old, task) => {
                    task.abort();
                    old.deregister().await.expect("a goodbye");
                }
            }
        };
        handle.spawn(bye).await.expect("a goodbye");
        self.crash();
    }

    fn in_order(&self) -> bool {
        self.stats.order.on.load(Relaxed)
    }
}

async fn connect(url: &str) -> RedisStore {
    let timeouts = RedisTimeouts {
        response: ms(500),
        connect: ms(500),
    };
    RedisStore::connect_with(url, timeouts)
        .await
        .expect("connect")
}

/// The heartbeat and the listener of v2.17.0.
async fn old_heart(
    fs: &FairShare,
    url: &str,
    keys: &SlotKeys,
    id: &str,
    config: SharedSlotsConfig,
) -> Heart {
    let old = OldGateway::connect(url, keys, id).await;
    // It did both at once. Should its report overtake the heartbeat, it is
    // refused, and the gateway uses its split for a second, beside the slots
    // the others hold; which is not what is tested here.
    let live = old.heartbeat(TTL).await.expect("a heartbeat");
    fs.enable_shared_slots(Arc::new(old.clone()), config);
    let (store, keys, woken) = (connect(url).await, keys.clone(), fs.clone());
    tokio::spawn(async move {
        let wake = move |pool: String| woken.wake(&pool);
        store.run_slot_release_listener(&keys, wake, |_| {}).await;
    });
    fs.set_replicas(live);
    let (beats, fs) = (old.clone(), fs.clone());
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(INTERVAL).await;
            if let Ok(live) = beats.heartbeat(TTL).await {
                fs.set_replicas(live);
            }
        }
    });
    Heart::Old(Box::new(old), task)
}

/// Which gateway a caller's next request goes to, by the caller's number and
/// the request's.
type Route = fn(&[Arc<Gateway>], usize, usize) -> usize;

fn any(gateways: &[Arc<Gateway>], caller: usize, request: usize) -> usize {
    (caller * 7 + request) % gateways.len()
}
fn last(gateways: &[Arc<Gateway>], _: usize, _: usize) -> usize {
    gateways.len() - 1
}
fn not_last(gateways: &[Arc<Gateway>], caller: usize, request: usize) -> usize {
    (caller + request) % (gateways.len() - 1)
}

struct World {
    /// How gateways reach Redis, and how the test does.
    url: String,
    conn: redis::aio::MultiplexedConnection,
    keys: SlotKeys,
    /// Those that are sent requests, as by a load balancer.
    open: RwLock<Vec<Arc<Gateway>>>,
    stopped: AtomicBool,
    running: AtomicUsize,
    most: AtomicUsize,
    longest_wait_ms: AtomicUsize,
    asked: AtomicUsize,
    served: AtomicUsize,
    /// Slot time in microseconds, by tenant.
    used: RwLock<BTreeMap<Uuid, AtomicUsize>>,
    /// Requests that were neither served nor on a gateway that died.
    lost: Mutex<Vec<String>>,
    /// How things stood when more ran than there are slots.
    over: Mutex<Vec<String>>,
}

impl World {
    async fn new(url: &str, gateways: &[Kind]) -> Arc<World> {
        World::through(url, url, gateways).await
    }

    /// The gateways reach Redis by `through`.
    async fn through(url: &str, through: &str, gateways: &[Kind]) -> Arc<World> {
        let client = redis::Client::open(url).expect("a Redis URL");
        let patience = Duration::from_secs(20);
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(patience)
            .set_response_timeout(patience);
        let conn = client.get_multiplexed_async_connection_with_config(&config);
        let world = Arc::new(World {
            url: through.into(),
            conn: conn.await.expect("connect"),
            keys: SlotKeys::with_prefix(&format!("obleth:test:{}", Uuid::new_v4())),
            open: RwLock::default(),
            stopped: AtomicBool::new(false),
            running: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            longest_wait_ms: AtomicUsize::new(0),
            asked: AtomicUsize::new(0),
            served: AtomicUsize::new(0),
            used: RwLock::default(),
            lost: Mutex::default(),
            over: Mutex::default(),
        });
        for kind in gateways {
            world.add(*kind).await;
        }
        // Those that came first have heard of those that came later.
        let n = gateways.len();
        let all = || world.all(|g| g.stats.replicas.load(Relaxed) == n);
        until("everybody knows of everybody", all).await;
        world
    }

    async fn add(&self, kind: Kind) -> Arc<Gateway> {
        let gateway = Gateway::start(self, kind).await;
        self.open.write().unwrap().push(gateway.clone());
        gateway
    }

    /// The gateway that has been here longest gets no more requests.
    fn take_first(&self) -> Arc<Gateway> {
        self.open.write().unwrap().remove(0)
    }

    fn all(&self, is: impl Fn(&Gateway) -> bool) -> bool {
        self.open.read().unwrap().iter().all(|g| is(g))
    }

    /// `callers` of `tenant`, each sending its next request when the last one
    /// ended.
    fn load(self: &Arc<Self>, tenant: Uuid, callers: usize, route: Route, sessions: bool) {
        self.used.write().unwrap().entry(tenant).or_default();
        for caller in 0..callers {
            let world = self.clone();
            tokio::spawn(async move {
                for request in 0.. {
                    if world.stopped.load(Relaxed) {
                        return;
                    }
                    let gateway = {
                        let open = world.open.read().unwrap();
                        let gateway = open[route(&open, caller, request)].clone();
                        gateway.inside.fetch_add(1, SeqCst);
                        gateway
                    };
                    let mut ask = AdmitRequest::new(tenant, MODEL, 1000).model_cap(CAP);
                    if sessions {
                        ask = ask.session(format!("{tenant}/{caller}"));
                    }
                    // Every caller at another point of the round: a tenant whose
                    // callers all run long at once has more slot time than
                    // what it is billed for says.
                    let run = ms(8 + (caller + request) as u64 % 8);
                    world.request(&gateway, tenant, ask, run).await;
                    gateway.inside.fetch_sub(1, SeqCst);
                }
            });
        }
    }

    async fn request(&self, on: &Gateway, tenant: Uuid, ask: AdmitRequest, run: Duration) {
        self.asked.fetch_add(1, Relaxed);
        let began = Instant::now();
        let answer = tokio::time::timeout(STUCK, on.fs.admit(ask)).await;
        let slot = match answer {
            Ok(Some(slot)) => slot,
            _ if on.dead.load(SeqCst) => {
                self.served.fetch_add(1, Relaxed);
                return;
            }
            Ok(None) => {
                let what = format!("refused by {} {:?}", on.name, on.kind);
                return self.lost.lock().unwrap().push(what);
            }
            Err(_) => {
                let what = format!("stuck on {} {:?}", on.name, on.kind);
                return self.lost.lock().unwrap().push(what);
            }
        };
        let waited = began.elapsed().as_millis() as usize;
        self.longest_wait_ms.fetch_max(waited, Relaxed);
        let running = self.running.fetch_add(1, SeqCst) + 1;
        if self.most.fetch_max(running, SeqCst).max(CAP) < running {
            let how = |g: &Arc<Gateway>| {
                let (mode, here) = (g.stats.mode(), g.stats.in_flight.load(Relaxed));
                format!("{} {:?} {mode:?} {} {here}", g.name, g.kind, g.in_order())
            };
            let all: Vec<String> = self.open.read().unwrap().iter().map(how).collect();
            let over = format!("{running} by one on {}; {}", on.name, all.join(", "));
            self.over.lock().unwrap().push(over);
        }
        let began = Instant::now();
        tokio::time::sleep(run).await;
        let us = began.elapsed().as_micros() as usize;
        self.used.read().unwrap()[&tenant].fetch_add(us, Relaxed);
        self.running.fetch_sub(1, SeqCst);
        drop(slot);
        on.served.fetch_add(1, Relaxed);
        self.served.fetch_add(1, Relaxed);
    }

    /// How the slot time of `time` was split, in percent. Longer on a slow
    /// machine: what is running is not to count for much.
    async fn shares(&self, tenants: &[Uuid], time: Duration) -> Vec<f64> {
        let read = || -> Vec<f64> {
            let used = self.used.read().unwrap();
            tenants
                .iter()
                .map(|t| used[t].load(Relaxed) as f64)
                .collect()
        };
        let (before, served) = (read(), self.served.load(Relaxed));
        tokio::time::sleep(time).await;
        let enough = || self.served.load(Relaxed) >= served + 30 * CAP;
        until("enough is served to tell the shares", enough).await;
        let used: Vec<f64> = read().iter().zip(before).map(|(a, b)| a - b).collect();
        let all: f64 = used.iter().sum();
        used.iter().map(|u| 100.0 * u / all).collect()
    }

    /// Everybody that can is in the order.
    async fn ordered(&self, what: &str) {
        until(what, || self.all(Gateway::in_order)).await;
    }

    /// Nobody asks any more: everybody who did was served, once, no slot is
    /// left, and when the gateways have gone nothing of the order is.
    async fn end(&self, what: &str) {
        self.stopped.store(true, Relaxed);
        let ended = || self.all(|g| g.inside.load(SeqCst) == 0);
        until(&format!("{what}: all have ended"), ended).await;
        let lost = self.lost.lock().unwrap().clone();
        assert!(
            lost.is_empty(),
            "{what}: {} lost: {:?}",
            lost.len(),
            lost[0]
        );
        assert_eq!(
            self.asked.load(Relaxed),
            self.served.load(Relaxed),
            "{what}"
        );
        let began = Instant::now();
        loop {
            let slots = self.slots().await;
            if slots.is_empty() {
                break;
            }
            assert!(began.elapsed() < TTL * 2, "{what}: slots left: {slots:?}");
            tokio::time::sleep(ms(20)).await;
        }
        while !self.open.read().unwrap().is_empty() {
            self.take_first().stop().await;
        }
        let slots = self.slots().await;
        assert!(slots.is_empty(), "{what}: slots left: {slots:?}");
        // Gateways without the order leave its keys to the next one with it.
        Gateway::start(self, On).await.stop().await;
        let prefix = &self.keys.order_prefix;
        for name in self.names().await {
            let kind = name[prefix.len()..].split(':').next().unwrap();
            // What the order keeps, what sessions did, and marks with a TTL.
            let kept = ["lines", "prices", "recent", "chain", "slots", "view"].contains(&kind);
            assert!(kept, "{what}: {name} is left");
        }
    }

    /// The most requests that ran at once since the last look.
    fn most(&self) -> usize {
        self.most.swap(self.running.load(SeqCst), SeqCst)
    }

    /// The same once all slots, or all but one, were in use at once: with more
    /// of them lost that never happens again, however slow the machine is.
    async fn most_when_full(&self, what: &str) -> usize {
        let mut most = 0;
        let full = || {
            most = most.max(self.most());
            most >= CAP - 1
        };
        until(&format!("{what}: all slots are in use"), full).await;
        most
    }

    /// The counts of slots in Redis that are not zero.
    async fn slots(&self) -> BTreeMap<String, i64> {
        let mut all = redis::cmd("HGETALL");
        let all = all.arg(&self.keys.totals);
        let all: BTreeMap<String, f64> = all.query_async(&mut self.conn.clone()).await.unwrap();
        // The others say until when somebody waits.
        let count = |name: &String| name == "g" || ["p|", "n|", "t|", "k|"].contains(&&name[..2]);
        let all = all.into_iter().filter(|(name, n)| count(name) && *n != 0.0);
        all.map(|(name, n)| (name, n as i64)).collect()
    }

    async fn names(&self) -> Vec<String> {
        let mut names = redis::cmd("KEYS");
        names.arg(format!("{}*", self.keys.order_prefix));
        names.query_async(&mut self.conn.clone()).await.unwrap()
    }

    /// Redis has lost everything, in one moment.
    async fn forget(&self) {
        let all = "for _, k in ipairs(redis.call('KEYS', ARGV[1])) do redis.call('DEL', k) end";
        let script = redis::Script::new(all);
        let mut call = script.prepare_invoke();
        call.arg(format!("{}*", self.keys.order_prefix));
        let _: () = call.invoke_async(&mut self.conn.clone()).await.unwrap();
    }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let began = Instant::now();
    while !ok() {
        assert!(began.elapsed() < STUCK, "timed out waiting: {what}");
        tokio::time::sleep(ms(5)).await;
    }
}

/// Three gateways of `from` are replaced by three of `to`, one at a time, and
/// then the other way round, while more is asked than there are slots for.
/// Every step begins with one gateway more, as a rolling update does.
async fn replace(from: Kind, to: Kind) {
    let Some(url) = redis_url() else {
        return;
    };
    let what = format!("{from:?} to {to:?}");
    let world = World::new(&url, &[from; 3]).await;
    world.ordered_as(from).await;
    let [a, b, agent] = [(); 3].map(|_| Uuid::new_v4());
    world.load(a, 24, any, false);
    world.load(b, 18, any, false);
    world.load(agent, 18, any, true);
    for (turn, kind) in [(1, to), (2, from)] {
        for _ in 0..3 {
            world.add(kind).await;
            tokio::time::sleep(ms(700)).await;
            let first = world.take_first();
            first.stop().await;
            assert!(first.served.load(Relaxed) > 0, "{what}: {}", first.name);
            tokio::time::sleep(ms(300)).await;
        }
        world.ordered_as(kind).await;
        let most = world.most_when_full(&format!("{what}, turn {turn}")).await;
        let over = world.over.lock().unwrap().join("; ");
        assert!(
            most <= CAP,
            "{what}, turn {turn}: {most} slots of {CAP}: {over}"
        );
        // With one order everybody has a third, wherever they ask.
        if kind.orders() {
            for share in world.shares(&[a, b, agent], ms(1500)).await {
                let even = (share - 100.0 / 3.0).abs() < 7.0;
                assert!(even, "{what}, turn {turn}: {share:.1}%");
            }
        }
    }
    let wait = world.longest_wait_ms.load(Relaxed);
    let served = world.served.load(Relaxed);
    println!("{what} and back: {served} served, the longest wait was {wait} ms");
    world.end(&what).await;
}

impl World {
    /// All are in the order if they can be, and none if not.
    async fn ordered_as(&self, kind: Kind) {
        let settled = || self.all(|g| g.in_order() == kind.orders());
        until(&format!("all are as {kind:?} should be"), settled).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_from_v2_17_and_back_under_load() {
    replace(V2_17, On).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switch_is_turned_on_and_off_under_load() {
    replace(Off, On).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_algorithm_is_changed_under_load() {
    replace(On, OnByWeight).await;
}

/// While gateways differ, nobody is in the order, and everybody is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_gateway_without_the_order_keeps_all_out_of_it() {
    let Some(url) = redis_url() else {
        return;
    };
    for other in [V2_17, Off, OnByWeight] {
        let world = World::new(&url, &[other, On, On]).await;
        let [a, b] = [(); 2].map(|_| Uuid::new_v4());
        world.load(a, 30, not_last, false);
        world.load(b, 18, last, false);
        tokio::time::sleep(ms(500)).await;
        world.most();
        for _ in 0..200 {
            tokio::time::sleep(ms(5)).await;
            assert!(
                world.all(|g| !g.in_order()),
                "in the order beside {other:?}"
            );
        }
        let served = |g: &Gateway| g.served.load(Relaxed) > 0;
        assert!(world.all(served), "beside {other:?}");
        // The odd one leaves: the others have the order, and soon.
        world.take_first().stop().await;
        let began = Instant::now();
        world.ordered("the order begins").await;
        let took = began.elapsed();
        assert!(took < super::JOINING + ms(1000), "{took:?} after {other:?}");
        let [share, _] = world.shares(&[a, b], ms(1500)).await[..] else {
            unreachable!()
        };
        assert!((share - 50.0).abs() < 7.0, "after {other:?}: {share:.1}%");
        // It comes back, and is served from the start.
        let odd = world.add(other).await;
        until("the order ends", || world.all(|g| !g.in_order())).await;
        until("the odd one is served", || odd.served.load(Relaxed) > 20).await;
        let most = world.most();
        assert!(most <= CAP, "beside {other:?}: {most} slots of {CAP}");
        println!("without {other:?} the order took {took:?} to begin");
        world.end(&format!("beside {other:?}")).await;
    }
}

/// A gateway dies with slots running and on offer. Whether those beside it
/// have the order or are of v2.17.0, they get all of its slots.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slots_of_a_dead_gateway_come_back() {
    let Some(url) = redis_url() else {
        return;
    };
    for with_old in [false, true] {
        let world = World::new(&url, &[On; 3]).await;
        world.ordered("the order begins").await;
        let [a, b] = [(); 2].map(|_| Uuid::new_v4());
        world.load(a, 24, any, false);
        world.load(b, 24, any, false);
        tokio::time::sleep(ms(500)).await;
        if with_old {
            world.add(V2_17).await;
        }
        world.take_first().crash();
        let died = Instant::now();
        let gone = || {
            let left = 2 + usize::from(with_old);
            world.all(|g| g.stats.replicas.load(Relaxed) == left)
        };
        until("its heartbeat runs out", gone).await;
        let took = died.elapsed();
        assert!(took < TTL + INTERVAL * 3, "{took:?}");
        world.most();
        let most = world.most_when_full("one died").await;
        tokio::time::sleep(ms(1000)).await;
        let most = most.max(world.most());
        assert!(most <= CAP, "{most} slots of {CAP}");
        world.end("one died").await;
    }
}

/// Redis loses everything while a gateway runs long requests and nothing else:
/// no call of its order is refused, so only its heartbeat finds out. The next
/// one puts its slots back, long before the regular report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slots_of_a_quiet_gateway_are_counted_again() {
    let Some(url) = redis_url() else {
        return;
    };
    let world = World::new(&url, &[On; 2]).await;
    world.ordered("the order begins").await;
    let long = {
        let open = world.open.read().unwrap()[0].clone();
        let ask = || AdmitRequest::new(Uuid::new_v4(), MODEL, 1).model_cap(CAP);
        [open.fs.admit(ask()).await, open.fs.admit(ask()).await]
    };
    assert_eq!(world.slots().await["g"], 2);
    // Just after a report, so that the next is far.
    world.forget().await;
    let forgot = Instant::now();
    while world.slots().await.get("g") != Some(&2) {
        assert!(forgot.elapsed() < INTERVAL * 5, "{:?}", world.slots().await);
        tokio::time::sleep(ms(10)).await;
    }
    drop(long);
    world.end("a quiet gateway").await;
}

/// The order's scripts fail, all of them and for as long as something is wrong
/// in Redis: the gateways are live all the same, and go on with claims.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_that_only_fails_is_done_without() {
    let Some(url) = redis_url() else {
        return;
    };
    let world = World::new(&url, &[On; 3]).await;
    world.ordered("the order begins").await;
    let [a, b] = [(); 2].map(|_| Uuid::new_v4());
    world.load(a, 30, not_last, false);
    world.load(b, 18, last, false);
    tokio::time::sleep(ms(500)).await;
    let mut conn = world.conn.clone();
    let mut wrong = redis::cmd("SET");
    wrong.arg(&world.keys.lines).arg("no hash");
    let _: () = wrong.query_async(&mut conn).await.unwrap();
    // More than a heartbeat's life.
    tokio::time::sleep(TTL).await;
    let served = world.served.load(Relaxed);
    let steady = |g: &Gateway| g.stats.replicas.load(Relaxed) == 3 && !g.in_order();
    for _ in 0..200 {
        tokio::time::sleep(ms(5)).await;
        assert!(world.all(steady), "three live gateways, without the order");
    }
    let served = world.served.load(Relaxed) - served;
    assert!(served > 50, "{served} served");

    // With that record gone nobody knows which others belong to it.
    world.forget().await;
    world.ordered("the order is back").await;
    tokio::time::sleep(ms(300)).await;
    world.most();
    let share = world.shares(&[a, b], ms(1500)).await[0];
    assert!((share - 50.0).abs() < 7.0, "{share:.1}%");
    let most = world.most();
    assert!(most <= CAP, "{most} slots of {CAP}");
    world.end("the order failed").await;
}

fn claim(tenant: Uuid) -> SlotClaim {
    SlotClaim {
        pool: format!("m:{MODEL}"),
        tenant,
        key: tenant,
        pool_cap: 1,
        global_cap: 64,
        tenant_cap: None,
        key_cap: None,
        hold: None,
        redeem_only: false,
        starving: false,
        sibling: None,
        background: false,
        slots: 1,
        floor: 0,
        model_cap: 1,
    }
}

/// One slot, on offer to a gateway that dies before it collects it, with
/// nobody left but one of v2.17.0.
#[tokio::test]
async fn a_gateway_of_v2_17_frees_what_was_on_offer() {
    let Some(url) = redis_url() else {
        return;
    };
    let store = connect(&url).await;
    let keys = SlotKeys::with_prefix(&format!("obleth:test:{}", Uuid::new_v4()));
    let by = |gateway: &str| OrderCaller {
        gateway: gateway.into(),
        algorithm: FairshareAlgorithm::Hierarchical,
        epoch: 1,
    };
    let (a, b) = (by("a"), by("b"));
    for one in [&a, &b] {
        let beat = store.slot_order_heartbeat(&keys, &one.gateway, one.algorithm, ms(1200));
        beat.await.unwrap();
        store
            .slot_order_reconcile(&keys, one, &[], false)
            .await
            .unwrap()
            .unwrap();
    }
    let config = OrderConfig {
        cap: 1,
        global_cap: 64,
        ..OrderConfig::default()
    };
    let pool = format!("m:{MODEL}");
    let waiter = |id: u64| OrderWaiter {
        id,
        cost: 10.0,
        slots: 1,
        group: "g".into(),
        group_weight: 1,
        tenant: Uuid::from_u128(id.into()),
        tenant_weight: 1,
        key: Uuid::from_u128(id.into()),
        key_weight: 1,
        line: 0,
        age_ms: 0,
        tenant_cap: 0,
        key_cap: 0,
        hold: None,
    };
    let arrive = |by: &OrderCaller, id: u64| {
        let (store, keys, by, config) = (&store, &keys, by.clone(), &config);
        let (pool, waiters) = (pool.clone(), [waiter(id)]);
        async move {
            let asked = store.slot_order_arrive(keys, &by, &pool, config, &waiters);
            asked.await.unwrap().unwrap().grants
        }
    };
    let grant = arrive(&a, 1).await.pop().expect("a free slot");
    assert!(arrive(&b, 2).await.is_empty());
    let release = OrderRelease {
        pool: pool.clone(),
        tenant: grant.tenant,
        key: grant.key,
        slots: 1,
        charged: grant.charged,
        end: OrderEnd::Settle {
            held_ms: 5.0,
            cost: 10.0,
        },
        hold: None,
    };
    let offered = Instant::now();
    store
        .slot_order_release(&keys, &a, &release)
        .await
        .unwrap()
        .unwrap();

    // Both are gone from here on. The slot is not free, and then it is.
    let old = OldGateway::connect(&url, &keys, "old").await;
    assert_eq!(old.heartbeat(TTL).await.unwrap(), 3);
    let (first, _) = old.acquire(claim(Uuid::new_v4())).await.unwrap();
    if offered.elapsed() < ms(240) {
        assert_eq!(first, AcquireOutcome::Denied(SlotDenial::Pool));
    }
    tokio::time::sleep(ms(260)).await;
    let (next, _) = old.acquire(claim(Uuid::new_v4())).await.unwrap();
    assert_eq!(next, AcquireOutcome::Granted);
    // Nor do they come back into an order that is no longer true.
    tokio::time::sleep(ms(1200)).await;
    assert_eq!(old.heartbeat(TTL).await.unwrap(), 1);
    let full = old.acquire(claim(Uuid::new_v4())).await.unwrap().0;
    assert_eq!(full, AcquireOutcome::Denied(SlotDenial::Pool));
    old.deregister().await.unwrap();
    let beat = store.slot_order_heartbeat(&keys, "c", a.algorithm, TTL);
    let live = beat.await.unwrap();
    assert!((live.live, live.ordered) == (1, true), "{live:?}");
    let c = by("c");
    store
        .slot_order_reconcile(&keys, &c, &[], false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        arrive(&c, 3).await.len(),
        1,
        "the slot is free for the order"
    );
    store
        .slot_order_deregister(&keys, "c", c.algorithm)
        .await
        .unwrap();
}

type Link = (String, tokio::task::JoinHandle<()>);

/// The id Redis gave to a new connection.
async fn client_id(redis: &mut tokio::net::TcpStream) -> Option<String> {
    redis.write_all(b"CLIENT ID\r\n").await.ok()?;
    let mut answer = String::new();
    while !answer.ends_with("\r\n") {
        answer.push(redis.read_u8().await.ok()?.into());
    }
    let id = answer.trim_end().strip_prefix(':');
    Some(id.unwrap_or_else(|| panic!("{answer}")).to_string())
}

/// A TCP relay to Redis. It can be cut, and it can refuse to connect anew.
struct Relay {
    port: u16,
    target: String,
    accept: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Each connection, and the id Redis knows it by. Its address would not
    /// do: Redis in a container may see another one.
    links: Arc<Mutex<Vec<Link>>>,
}

impl Relay {
    /// The relay, and the URL to it.
    async fn start(url: &str) -> (Relay, String) {
        let target = url.trim_start_matches("redis://");
        let target = target.split('/').next().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay = Relay {
            port,
            target: target.into(),
            accept: Mutex::default(),
            links: Arc::default(),
        };
        relay.serve(listener);
        (relay, url.replacen(target, &format!("127.0.0.1:{port}"), 1))
    }

    fn serve(&self, listener: tokio::net::TcpListener) {
        let (target, links) = (self.target.clone(), self.links.clone());
        let accept = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let Ok(mut outbound) = tokio::net::TcpStream::connect(&target).await else {
                    continue;
                };
                let Some(id) = client_id(&mut outbound).await else {
                    continue;
                };
                let link = tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                });
                links.lock().unwrap().push((id, link));
            }
        });
        *self.accept.lock().unwrap() = Some(accept);
    }

    /// Nobody gets a new connection.
    async fn refuse(&self) {
        let accept = self.accept.lock().unwrap().take();
        if let Some(accept) = accept {
            accept.abort();
            let _ = accept.await;
        }
    }

    async fn cut(&self) {
        self.refuse().await;
        for (_, link) in self.links.lock().unwrap().drain(..) {
            link.abort();
        }
    }

    async fn restore(&self) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port));
        self.serve(listener.await.unwrap());
    }
}

/// Redis cannot be reached for `outage`, which it may also have used to lose
/// all it had. Returns the most that ran at once, from the outage until all
/// was well again, and for how long only some gateways had seen the others.
async fn outage(kind: Kind, outage: Duration, forgets: bool) -> (usize, usize) {
    let url = redis_url().unwrap();
    let (relay, through) = Relay::start(&url).await;
    let world = World::through(&url, &through, &[kind; 3]).await;
    world.ordered_as(kind).await;
    let [a, b] = [(); 2].map(|_| Uuid::new_v4());
    world.load(a, 30, not_last, false);
    world.load(b, 18, last, false);
    tokio::time::sleep(ms(1000)).await;
    let what = format!("{kind:?}, {outage:?} without Redis");
    let before = world.most();
    assert!(before <= CAP, "{what}: {before} before it");

    relay.cut().await;
    let (cut, served) = (Instant::now(), world.served.load(Relaxed));
    tokio::time::sleep(outage).await;
    let during = world.served.load(Relaxed) - served;
    assert!(during > 0, "{what}: nobody was served");
    if forgets {
        world.forget().await;
    }
    let most_without = world.most();
    relay.restore().await;
    let mut fewest = 3;
    let back = Instant::now();
    // Everybody has been heard of again after a heartbeat, and what ran then
    // has ended.
    let well = |g: &Gateway| {
        let shared = g.stats.mode() == obleth_fairshare::SlotMode::Shared;
        g.stats.replicas.load(Relaxed) == 3 && shared && g.in_order() == kind.orders()
    };
    let mut since = None;
    while since.is_none_or(|t: Instant| t.elapsed() < ms(600)) {
        assert!(back.elapsed() < STUCK, "{what}: it does not come back");
        tokio::time::sleep(ms(2)).await;
        let open = world.open.read().unwrap();
        let known = open.iter().map(|g| g.stats.replicas.load(Relaxed));
        fewest = fewest.min(known.min().unwrap());
        since = match open.iter().all(|g| well(g)) {
            true => since.or_else(|| Some(Instant::now())),
            false => None,
        };
    }
    let took = back.elapsed() - ms(600);
    let most_after = world.most();
    println!(
        "{what}{}: {:.0}/s before, {:.0}/s during, back after {took:?}; most at once {} during, \
         {most_after} on the way back; fewest gateways seen {fewest}",
        if forgets { " and emptied" } else { "" },
        served as f64,
        during as f64 / (back - cut).as_secs_f64(),
        most_without,
    );
    tokio::time::sleep(ms(1000)).await;
    let after = world.most();
    assert!(after <= CAP, "{what}: {after} slots of {CAP} afterwards");
    if kind.orders() {
        let share = world.shares(&[a, b], ms(1500)).await[0];
        assert!((share - 50.0).abs() < 7.0, "{what}: {share:.1}% afterwards");
    }
    world.end(&what).await;
    (most_after, fewest)
}

fn outage_time() -> Duration {
    let set = std::env::var("OBLETH_TEST_OUTAGE_SECS").ok();
    Duration::from_secs(set.and_then(|s| s.parse().ok()).unwrap_or(2))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cannot_be_reached_for_a_while() {
    if redis_url().is_none() {
        return;
    }
    outage(On, outage_time(), false).await;
}

/// Longer than heartbeats last: the first one back finds nobody else, and
/// must not take itself for the only one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_comes_back_after_every_heartbeat_ran_out() {
    if redis_url().is_none() {
        return;
    }
    let (_, fewest) = outage(On, TTL + ms(1000), false).await;
    assert_eq!(fewest, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_comes_back_empty() {
    if redis_url().is_none() {
        return;
    }
    let (_, fewest) = outage(On, ms(1000), true).await;
    assert_eq!(fewest, 3);
}

/// What the switch changes when Redis is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a comparison, about a minute"]
async fn outages_with_and_without_the_order() {
    if redis_url().is_none() {
        return;
    }
    for (time, forgets) in [
        (ms(1000), true),
        (outage_time(), false),
        (TTL + ms(1000), false),
    ] {
        for kind in [Off, On, Off, On] {
            outage(kind, time, forgets).await;
        }
    }
}

/// The gateway that waits hears no pokes, and cannot subscribe again for a
/// while: it asks more often, and nobody waits longer for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_subscription_is_made_up_for() {
    let Some(url) = redis_url() else {
        return;
    };
    let (relay, through) = Relay::start(&url).await;
    let world = World::through(&url, &through, &[On; 3]).await;
    world.ordered("the order begins").await;
    let listening = |g: &Gateway| g.stats.order.listening.load(Relaxed);
    until("all listen", || world.all(listening)).await;
    let [a, b] = [(); 2].map(|_| Uuid::new_v4());
    world.load(a, 30, not_last, false);
    world.load(b, 18, last, false);
    tokio::time::sleep(ms(500)).await;

    relay.refuse().await;
    let mut conn = world.conn.clone();
    let mut list = redis::cmd("CLIENT");
    list.arg("LIST").arg("TYPE").arg("pubsub");
    let list: String = list.query_async(&mut conn).await.unwrap();
    let ours: Vec<String> = {
        let links = relay.links.lock().unwrap();
        links.iter().map(|(id, _)| id.clone()).collect()
    };
    let mut killed = 0;
    for line in list.lines() {
        let id = line.split(' ').find_map(|part| part.strip_prefix("id="));
        let id = id.unwrap().to_string();
        if ours.contains(&id) {
            let mut kill = redis::cmd("CLIENT");
            kill.arg("KILL").arg("ID").arg(id);
            killed += kill.query_async::<usize>(&mut conn).await.unwrap_or(0);
        }
    }
    // Pokes and releases, on each.
    assert_eq!(killed, 6);
    until("all know that they hear nothing", || {
        world.all(|g| !listening(g))
    })
    .await;
    world.longest_wait_ms.store(0, Relaxed);
    let served = world.served.load(Relaxed);
    let deaf = world.shares(&[a, b], ms(1500)).await[0];
    let deaf_served = world.served.load(Relaxed) - served;
    let wait = world.longest_wait_ms.load(Relaxed);
    assert!(world.all(Gateway::in_order), "the order goes on");

    relay.restore().await;
    until("all listen again", || world.all(listening)).await;
    let served = world.served.load(Relaxed);
    let heard = world.shares(&[a, b], ms(1500)).await[0];
    let heard_served = world.served.load(Relaxed) - served;
    println!(
        "without pokes A had {deaf:.1}%, {deaf_served} served, the longest wait {wait} ms; with \
         them {heard:.1}%, {heard_served} served"
    );
    assert!((heard - 50.0).abs() < 7.0, "{heard:.1}%");
    // Offers are then collected in turns of the polls, not at once.
    assert!((deaf - 50.0).abs() < 15.0, "without pokes: {deaf:.1}%");
    let most = world.most();
    assert!(most <= CAP, "{most} slots of {CAP}");
    world.end("without pokes").await;
}
