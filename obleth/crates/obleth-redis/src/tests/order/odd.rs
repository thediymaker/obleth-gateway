//! Names and numbers nobody would choose, and a Redis that has lost a part
//! of what it kept.

use super::*;

const ODD_GATEWAYS: [&str; 4] = ["a b", "a|1", "\0\n:\"", "offer:\u{65e5}\u{672c}|2"];
const ODD_POOLS: [&str; 7] = [
    "m:a b:c",
    "b:a b:c",
    "m:",
    "b:",
    "",
    "m:nul\0%s\\",
    "m:\u{65e5}\u{672c}|\u{1f600}",
];
const ODD_GROUPS: [&str; 5] = ["", "|", "a b", "\0", "\u{65e5}\u{672c}"];

/// A few gateways that arrive, end and leave at random.
struct Odd {
    both: Both,
    dice: Dice,
    lines: [u64; 4],
    waiting: Vec<(usize, u64)>,
    running: Vec<(usize, OrderGrant)>,
    last_id: u64,
}

impl Odd {
    async fn new(store: RedisStore, seed: u64) -> Self {
        let algorithm = if seed.is_multiple_of(2) { H } else { W };
        let mut odd = Odd {
            both: Both::new(store, algorithm).await,
            dice: Dice(seed * 7_919 + 3),
            lines: [0; 4],
            waiting: Vec::new(),
            running: Vec::new(),
            last_id: 0,
        };
        for (g, name) in ODD_GATEWAYS.iter().enumerate() {
            odd.both.heartbeat(name).await;
            let by = odd.by(g);
            odd.both.reconcile(&by, &[], false).await.unwrap();
        }
        odd
    }

    fn by(&self, g: usize) -> OrderCaller {
        self.both.by(ODD_GATEWAYS[g], 1)
    }

    fn took(&mut self, g: usize, reply: obleth_fairshare::cluster::OrderReply) {
        if reply.line != self.lines[g] {
            // Its requests were voided. A real one would send them again.
            self.lines[g] = reply.line;
            self.waiting.retain(|(of, _)| *of != g);
        }
        for grant in reply.grants {
            self.waiting.retain(|(_, id)| *id != grant.id);
            self.running.push((g, grant));
        }
    }

    async fn step(&mut self) {
        self.both.now += self.dice.roll(40);
        let g = self.dice.roll(4) as usize;
        let by = self.by(g);
        let answer = match self.dice.roll(20) {
            0..=8 => {
                let d = &mut self.dice;
                self.last_id += 1;
                let (group, tenant) = (d.roll(5) as usize, d.roll(3));
                let tenant = Uuid::from_u128(u128::MAX - u128::from(tenant));
                let weights = [1, 2, 3, 1_000_003, 1 << 52];
                let waiter = OrderWaiter {
                    id: self.last_id,
                    line: 0,
                    age_ms: d.one(&[0, 0, 7, u64::from(u32::MAX)]),
                    cost: d.one(&[0.0, 5e-324, 1e-9, 0.1, 3.0, 1e15, 1e200]),
                    slots: d.one(&[1, 1, 1, 2, 1_000_000]),
                    group: ODD_GROUPS[group].into(),
                    group_weight: weights[group],
                    tenant,
                    tenant_weight: d.one(&weights),
                    tenant_cap: 0,
                    key: Uuid::from_u128(tenant.as_u128() / 2 + u128::from(d.roll(2))),
                    key_weight: d.one(&weights),
                    key_cap: 0,
                    hold: d.percent(30).then(|| d.one(&ODD_GROUPS[1..]).to_string()),
                };
                let cap = d.one(&[1, 2, 5]);
                let config = OrderConfig {
                    cap,
                    model_cap: cap,
                    floor: d.roll(2) as usize,
                    global_cap: d.one(&[6, usize::MAX >> 12]),
                    global_share: 6,
                };
                self.waiting.push((g, self.last_id));
                let pool = d.one(&ODD_POOLS);
                self.both.arrive(&by, pool, &config, &[waiter]).await
            }
            9..=15 if !self.running.is_empty() => {
                let i = self.dice.roll(self.running.len() as u64) as usize;
                let (g, grant) = self.running.swap_remove(i);
                let by = self.by(g);
                let d = &mut self.dice;
                let held_ms = d.one(&[0.0, 1e-3, 40.0, 1e12]);
                let cost = d.one(&[0.0, 1e-9, 40.0, 1e200]);
                let hold = d.percent(50).then(|| SlotHold {
                    id: d.one(&ODD_GROUPS[1..]).to_string(),
                    ttl: Duration::from_millis(1 + d.roll(300)),
                    max_held: 2,
                    arrived_ago: Duration::from_millis(5),
                    remember: Duration::from_secs(1),
                    max_run: 2,
                });
                let release = OrderRelease {
                    pool: grant.pool,
                    tenant: grant.tenant,
                    key: grant.key,
                    slots: grant.slots,
                    charged: grant.charged,
                    end: OrderEnd::Settle { held_ms, cost },
                    hold,
                };
                let answer = self.both.release(&by, &release).await;
                return self.took(g, answer.unwrap());
            }
            16 if !self.waiting.is_empty() => {
                let i = self.dice.roll(self.waiting.len() as u64) as usize;
                let (g, id) = self.waiting.swap_remove(i);
                let by = self.by(g);
                let answer = self.both.leave(&by, &[id]).await;
                return self.took(g, answer.unwrap());
            }
            17 => {
                self.both.heartbeat(ODD_GATEWAYS[g]).await;
                return;
            }
            18 => {
                let pool = self.dice.one(&ODD_POOLS);
                let tenants: Vec<Uuid> = (0..3).map(|n| Uuid::from_u128(u128::MAX - n)).collect();
                self.both.usage(pool, &tenants, &tenants).await;
                return;
            }
            _ => {
                let pool = self.dice.one(&ODD_POOLS).to_string();
                let mut aside = Vec::new();
                if self.dice.percent(5) {
                    aside.push((aside_name(self.dice.one(&ODD_POOLS)), 40));
                }
                self.both.set_aside(&by, &[], &[pool], &aside).await
            }
        };
        self.took(g, answer.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn odd_names_and_numbers_come_out_alike() {
    if test_store().await.is_none() {
        return;
    }
    let first = size("ORDER_FIRST_SEED", 0);
    let runs = (first..first + size("ORDER_SEEDS", 24)).map(|seed| async move {
        let run = tokio::spawn(async move {
            let store = test_store().await.unwrap();
            let mut odd = Odd::new(store, seed).await;
            let mut given = 0;
            for step in 0..400 {
                odd.step().await;
                given = given.max(odd.running.len());
                if step % 20 == 19 {
                    odd.both.compare().await;
                }
            }
            odd.both.drop_keys().await;
            given
        });
        let given = run.await.unwrap_or_else(|_| panic!("seed {seed} failed"));
        assert!(given > 0);
    });
    let mut runs = futures_util::stream::iter(runs).buffer_unordered(4);
    while runs.next().await.is_some() {}
}

/// A gateway as a real one is, as far as this goes: whatever goes wrong, it
/// starts over with what it runs and what waits.
#[derive(Default)]
struct Real {
    epoch: u64,
    line: u64,
    lost: bool,
    waiting: BTreeMap<u64, (OrderWaiter, u64)>,
    running: Vec<OrderGrant>,
}

struct Plant {
    store: RedisStore,
    keys: SlotKeys,
    now: u64,
    gateways: [Real; 2],
    last_id: u64,
    errors: Vec<String>,
}

impl Plant {
    async fn new(store: RedisStore) -> Self {
        let mut keys = replica_test_key();
        keys.test_clock = format!("{}clock", keys.order_prefix);
        let mut plant = Plant {
            store,
            keys,
            now: 1_700_000_000_000,
            gateways: Default::default(),
            last_id: 0,
            errors: Vec::new(),
        };
        for gateway in &mut plant.gateways {
            gateway.lost = true;
        }
        plant.beat().await;
        plant
    }

    fn by(&self, g: usize) -> OrderCaller {
        OrderCaller {
            gateway: format!("gw{g}"),
            algorithm: H,
            epoch: self.gateways[g].epoch,
        }
    }

    async fn pass(&mut self, ms: u64) {
        self.now += ms;
        let mut conn = self.store.conn.clone();
        let _: () = conn.set(&self.keys.test_clock, self.now).await.unwrap();
    }

    async fn beat(&mut self) {
        self.pass(0).await;
        for g in 0..2 {
            let (keys, ttl) = (&self.keys, Duration::from_millis(TTL));
            let name = format!("gw{g}");
            let live = self.store.slot_order_heartbeat(keys, &name, H, ttl).await;
            if let Err(e) = live {
                self.failed(g, &e);
            }
        }
    }

    fn failed(&mut self, g: usize, e: &dyn std::fmt::Display) {
        self.errors.push(e.to_string());
        self.gateways[g].lost = true;
    }

    fn took(&mut self, g: usize, answer: crate::Result<OrderAnswer>) {
        let reply = match answer {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => return self.gateways[g].lost = true,
            Err(e) => return self.failed(g, &e),
        };
        let gateway = &mut self.gateways[g];
        gateway.line = reply.line;
        for grant in reply.grants {
            gateway.waiting.remove(&grant.id).expect("it waited");
            gateway.running.push(grant);
        }
    }

    fn ask(&mut self, g: usize, pool: usize) {
        self.last_id += 1;
        let n = self.last_id;
        let waiter = OrderWaiter {
            id: n,
            line: pool as u64,
            age_ms: 0,
            cost: 10.0 + n as f64,
            slots: 1,
            group: format!("g{}", n % 2),
            group_weight: 1,
            tenant: Uuid::from_u128(1 + u128::from(n % 4)),
            tenant_weight: 1,
            tenant_cap: usize::from(n.is_multiple_of(4)),
            key: Uuid::from_u128(100 + u128::from(n % 8)),
            key_weight: 1,
            key_cap: 0,
            hold: n.is_multiple_of(3).then(|| format!("s{}", n % 8)),
        };
        self.gateways[g].waiting.insert(n, (waiter, 0));
    }

    /// What a gateway does in a moment.
    async fn turn(&mut self, g: usize, end: usize) {
        let (store, keys) = (self.store.clone(), self.keys.clone());
        if self.gateways[g].lost {
            let gateway = &mut self.gateways[g];
            (gateway.epoch, gateway.lost) = (gateway.epoch + 1, false);
            gateway.waiting.values_mut().for_each(|(_, line)| *line = 0);
            let mut pools: BTreeMap<&str, PoolHoldings> = BTreeMap::new();
            for r in &gateway.running {
                let pool = pools.entry(&r.pool).or_default();
                pool.pool = r.pool.clone();
                (pool.in_flight, pool.slots) = (pool.in_flight + 1, pool.slots + 1);
                for (list, id) in [(&mut pool.tenants, r.tenant), (&mut pool.keys, r.key)] {
                    match list.iter_mut().find(|(known, _)| *known == id) {
                        Some((_, n)) => *n += 1,
                        None => list.push((id, 1)),
                    }
                }
            }
            let holdings: Vec<PoolHoldings> = pools.into_values().collect();
            let by = self.by(g);
            let answer = store.slot_order_reconcile(&keys, &by, &holdings, false);
            let answer = answer.await;
            self.took(g, answer);
        }
        for (i, pool) in ["m:a", "b:a", "m:c"].iter().enumerate() {
            let gateway = &mut self.gateways[g];
            let line = gateway.line;
            let out = gateway.waiting.values_mut();
            let out = out.filter(|(w, at)| w.line == i as u64 && (*at != line || line == 0));
            let out: Vec<OrderWaiter> = out
                .map(|(w, at)| {
                    *at = line;
                    OrderWaiter {
                        line: 0,
                        ..w.clone()
                    }
                })
                .collect();
            if out.is_empty() || gateway.lost {
                continue;
            }
            let config = OrderConfig {
                cap: 2,
                model_cap: 2,
                floor: 1,
                global_cap: 4,
                global_share: 3,
            };
            let by = self.by(g);
            let answer = store.slot_order_arrive(&keys, &by, pool, &config, &out);
            let answer = answer.await;
            self.took(g, answer);
        }
        for n in 0..end {
            if self.gateways[g].lost || self.gateways[g].running.is_empty() {
                break;
            }
            let grant = self.gateways[g].running.remove(0);
            let hold = (n == 0).then(|| SlotHold {
                id: format!("s{}", grant.id % 8),
                ttl: Duration::from_millis(300),
                max_held: 2,
                arrived_ago: Duration::from_millis(10),
                remember: Duration::from_secs(5),
                max_run: 2,
            });
            let release = OrderRelease {
                pool: grant.pool,
                tenant: grant.tenant,
                key: grant.key,
                slots: grant.slots,
                charged: grant.charged,
                end: OrderEnd::Settle {
                    held_ms: 20.0,
                    cost: 12.0,
                },
                hold,
            };
            let by = self.by(g);
            let answer = store.slot_order_release(&keys, &by, &release).await;
            self.took(g, answer);
        }
        if !self.gateways[g].lost {
            let by = self.by(g);
            let ms = Duration::from_millis(700);
            let answer = store.slot_order_poll(&keys, &by, &[], &[], ms, &[]).await;
            self.took(g, answer);
        }
    }

    /// With a line in every pool, something on offer, and slots held.
    async fn fill(&mut self) {
        for i in 0..36 {
            self.ask(i % 2, i / 2 % 3);
        }
        for _ in 0..3 {
            self.pass(20).await;
            for g in 0..2 {
                self.turn(g, 1).await;
            }
        }
        assert_eq!(self.errors, Vec::<String>::new());
    }
}

/// Redis may evict a key to make room, and people delete some by hand. That
/// may cost the order what it knew, and one call its answer, but all that
/// waits is served soon.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_that_is_lost_stops_nobody_for_long() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut conn = store.conn.clone();
    let mut names = Vec::new();
    for i in 0.. {
        let mut plant = Plant::new(store.clone()).await;
        plant.fill().await;
        let prefix = plant.keys.order_prefix.clone();
        let keys: Vec<String> = conn.keys(format!("{prefix}*")).await.unwrap();
        if i == 0 {
            names = keys.iter().map(|k| k[prefix.len()..].into()).collect();
            // The test's own; and what a gateway holds, whose loss leaves
            // the totals too high whether there is an order or not.
            names.retain(|name: &String| name != "clock" && !name.starts_with("held:"));
            assert!(names.len() > 12, "{names:?}");
        }
        let Some(name) = names.get(i) else {
            let _: () = conn.del(keys).await.unwrap();
            break;
        };
        let gone: usize = conn.del(format!("{prefix}{name}")).await.unwrap();
        assert_eq!(gone, 1, "{name}");
        let busy = |g: &Real| !g.waiting.is_empty() || !g.running.is_empty();
        let mut turns = 0;
        while plant.gateways.iter().any(busy) {
            let errors = &plant.errors;
            assert!(turns < 40 && errors.len() < 2, "without {name}: {errors:?}");
            if turns % 25 == 0 {
                plant.beat().await;
            }
            plant.pass(100).await;
            for g in 0..2 {
                plant.turn(g, 2).await;
            }
            turns += 1;
        }
        let left: Vec<String> = conn.keys(format!("{prefix}*")).await.unwrap();
        // Nobody would ever look at these again.
        let of_requests = |key: &&String| {
            let name = &key[prefix.len()..];
            name.starts_with("waits:") || name.starts_with("offers:")
        };
        let forgotten: Vec<&String> = left.iter().filter(of_requests).collect();
        assert!(forgotten.is_empty(), "without {name}: {forgotten:?}");
        let _: () = conn.del(left).await.unwrap();
    }
}

/// Without the record of the lines nobody knows which waiting requests and
/// offers there are, and they are keys of their own. An order that ends then,
/// here as its gateways go over to another algorithm, takes them along.
#[tokio::test]
async fn an_order_whose_lines_are_lost_leaves_nothing_behind() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut plant = Plant::new(store.clone()).await;
    plant.fill().await;
    let mut conn = store.conn.clone();
    let prefix = plant.keys.order_prefix.clone();
    let of_requests = |all: Vec<String>| {
        let mut names = all.into_iter().map(|k| k[prefix.len()..].to_string());
        names.any(|name| name.starts_with("waits:") || name.starts_with("offers:"))
    };
    let all: Vec<String> = conn.keys(format!("{prefix}*")).await.unwrap();
    assert!(of_requests(all));
    let gone: usize = conn.del(&plant.keys.lines).await.unwrap();
    assert_eq!(gone, 1);
    plant.beat().await;
    let ttl = Duration::from_millis(TTL);
    for g in ["gw0", "gw1"] {
        let beat = store.slot_order_heartbeat(&plant.keys, g, W, ttl);
        beat.await.unwrap();
    }
    let all: Vec<String> = conn.keys(format!("{prefix}*")).await.unwrap();
    assert!(!of_requests(all.clone()), "{all:?}");
    let _: () = conn.del(all).await.unwrap();
}

/// More pools than one heartbeat looks after.
#[tokio::test]
async fn heartbeats_go_around_among_the_pools_alike() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut odd = Odd::new(store, 0).await;
    let (by, tenants) = (odd.by(0), 60);
    let config = OrderConfig {
        cap: 1_000,
        model_cap: 1_000,
        floor: 0,
        global_cap: 10_000,
        global_share: 10_000,
    };
    // One runs in each pool, and in some many others are done and ahead of it.
    for n in 0..45 {
        let pool = format!("m:{n}");
        let tenants = if n % 3 == 0 { tenants } else { 2 };
        let waiters: Vec<OrderWaiter> = (0..tenants)
            .map(|tenant| OrderWaiter {
                id: 1_000 * n + tenant,
                line: 0,
                age_ms: 0,
                cost: 10.0,
                slots: 1,
                group: "g".into(),
                group_weight: 1,
                tenant: Uuid::from_u128(u128::from(tenant)),
                tenant_weight: 1,
                tenant_cap: 0,
                key: Uuid::from_u128(1 << 70 | u128::from(tenant)),
                key_weight: 1,
                key_cap: 0,
                hold: None,
            })
            .collect();
        let mut grants = Vec::new();
        for some in waiters.chunks(ORDER_BATCH) {
            let reply = odd.both.arrive(&by, &pool, &config, some).await.unwrap();
            grants.extend(reply.grants);
            for _ in 0..some.len() / 8 {
                let reply = odd.both.poll(&by, &[], &[]).await.unwrap();
                grants.extend(reply.grants);
            }
        }
        for grant in grants.drain(1..) {
            let release = OrderRelease {
                pool: grant.pool,
                tenant: grant.tenant,
                key: grant.key,
                slots: 1,
                charged: grant.charged,
                end: OrderEnd::Settle {
                    held_ms: 1.0,
                    cost: 10.0,
                },
                hold: None,
            };
            odd.both.release(&by, &release).await.unwrap();
        }
    }
    let mut looked_at = BTreeSet::new();
    for _ in 0..6 {
        odd.both.now += 1;
        odd.both.heartbeat(ODD_GATEWAYS[0]).await;
        let kept = odd.both.compare().await;
        let shared = kept.iter().find(|line| line.starts_with("shared")).unwrap();
        let at = shared.split(' ').find(|word| word.starts_with("beat="));
        looked_at.insert(at.unwrap().to_string());
    }
    assert!(looked_at.len() > 2, "{looked_at:?}");
    odd.both.drop_keys().await;
}
