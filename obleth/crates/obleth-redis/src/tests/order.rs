//! The order's scripts against `ClusterOrder`, which says what is right:
//! the same calls go to both, and every answer and everything they keep has
//! to be the same, doubles by their bits. The clock is the test's.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use futures_util::StreamExt;
use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::{
    aside_name, OrderAnswer, OrderArrivals, OrderCaller, OrderConfig, OrderEnd, OrderExchange,
    OrderGrant, OrderLive, OrderRefusal, OrderRelease, OrderReply, OrderUsage, OrderWaiter,
    ALL_ASIDE,
};
use obleth_fairshare::{
    ClusterOrder, OrderSeed, PoolHoldings, SeedGroup, SeedKey, SeedTenant, SlotHold,
};

use crate::test_util::{connect_for_tests, replica_test_key, test_store};
use crate::*;

mod chaos;
mod odd;

const H: FairshareAlgorithm = FairshareAlgorithm::Hierarchical;
const W: FairshareAlgorithm = FairshareAlgorithm::Weighted;
const TTL: u64 = 15_000;

/// Names that sort one way by their bytes and another way in most locales.
const GATEWAYS: [&str; 5] = ["gw-a", "GW-b", "gw_B", "gw|1", "\u{e9}-gw"];
const POOLS: [&str; 7] = [
    "m:Zeta", "b:Zeta", "m:alpha", "b:alpha", "m:a|b", "u", "m:\u{e4}",
];
const GROUPS: [&str; 5] = ["b", "B", "_a", "\u{e9}", "a|b"];

const DUMP: &str = concat!(
    include_str!("../scripts/order_store.lua"),
    include_str!("../scripts/order_rules.lua"),
    include_str!("../scripts/order_cluster.lua"),
    include_str!("order_dump.lua"),
);

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        let next = self.0.wrapping_mul(6_364_136_223_846_793_005);
        self.0 = next.wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % sides
    }

    fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.roll(of.len() as u64) as usize].clone()
    }

    fn percent(&mut self, n: u64) -> bool {
        self.roll(100) < n
    }

    fn cost(&mut self) -> f64 {
        match self.roll(20) {
            0 => 0.0,
            1 => 1.0e6 / 3.0,
            _ => 1.0 + self.roll(1 << 30) as f64 / 1.0e6,
        }
    }
}

/// The model and a corner of a real Redis, given the same calls.
struct Both {
    model: ClusterOrder,
    store: RedisStore,
    keys: SlotKeys,
    dump: redis::Script,
    /// `REPLICA_HEARTBEAT`, `SLOT_ACQUIRE` and `SLOT_RELEASE` on the test's
    /// clock.
    old_heartbeat: redis::Script,
    acquire: redis::Script,
    unclaim: redis::Script,
    now: u64,
    algorithm: FairshareAlgorithm,
    /// The algorithm the order that is there was made by.
    ordered_by: FairshareAlgorithm,
    /// Hears what wakes gateways that claim, once a model is set aside.
    claims: Option<redis::aio::PubSub>,
}

/// An answer without the time Redis took for it, which the model knows
/// nothing of.
trait Untimed: Sized {
    fn untimed(self) -> Self {
        self
    }

    /// Whether nothing but the order can have woken who claims.
    fn in_order(&self) -> bool {
        true
    }
}

impl Untimed for () {
    /// A farewell does not tell.
    fn in_order(&self) -> bool {
        false
    }
}
impl Untimed for OrderUsage {}

impl Untimed for OrderAnswer {
    fn untimed(self) -> Self {
        self.map(|reply| OrderReply {
            script_us: 0,
            ..reply
        })
    }
}

impl Untimed for OrderLive {
    fn untimed(self) -> Self {
        OrderLive {
            script_us: 0,
            ..self
        }
    }

    fn in_order(&self) -> bool {
        self.ordered
    }
}

/// Both sides' answers to one call, which have to be the same.
macro_rules! both {
    ($both:ident, $what:expr, $model:expr, $redis:expr) => {{
        $both.set_clock().await;
        let hears = $both.model.sets_aside();
        if hears {
            $both.woken().await;
        }
        let model = $model;
        let redis = $redis.await.unwrap_or_else(|e| panic!("{}: {e}", $what));
        let redis = redis.untimed();
        assert_eq!(format!("{model:?}"), format!("{redis:?}"), "{}", $what);
        let wakes: Vec<String> = $both.model.take_wake().into_iter().collect();
        if hears && $both.model.sets_aside() && model.in_order() {
            assert_eq!(wakes, $both.woken().await, "{}", $what);
        }
        model
    }};
}

impl Both {
    async fn new(store: RedisStore, algorithm: FairshareAlgorithm) -> Self {
        let mut keys = replica_test_key();
        keys.test_clock = format!("{}clock", keys.order_prefix);
        let time = "redis.call('TIME')";
        let clock = format!(
            "(function() local ms = tonumber(redis.call('GET', '{}')) \
             return {{ math.floor(ms / 1000), ms % 1000 * 1000 }} end)()",
            keys.test_clock
        );
        let timed = |script: &str| {
            assert_eq!(script.matches(time).count(), 1);
            redis::Script::new(&script.replace(time, &clock))
        };
        Both {
            model: ClusterOrder::default(),
            store,
            keys,
            dump: redis::Script::new(DUMP),
            old_heartbeat: timed(scripts::REPLICA_HEARTBEAT),
            acquire: timed(scripts::SLOT_ACQUIRE),
            unclaim: timed(scripts::SLOT_RELEASE),
            now: 1_700_000_000_000,
            algorithm,
            ordered_by: algorithm,
            claims: None,
        }
    }

    async fn set_clock(&self) {
        let mut conn = self.store.conn.clone();
        let _: () = conn.set(&self.keys.test_clock, self.now).await.unwrap();
    }

    fn by(&self, gateway: &str, epoch: u64) -> OrderCaller {
        OrderCaller {
            gateway: gateway.into(),
            algorithm: self.algorithm,
            epoch,
        }
    }

    async fn arrive(
        &mut self,
        by: &OrderCaller,
        pool: &str,
        config: &OrderConfig,
        waiters: &[OrderWaiter],
    ) -> OrderAnswer {
        both!(
            self,
            format!("arrive {by:?} {pool} {config:?} {waiters:?}"),
            self.model.arrive(by, self.now, pool, config, waiters),
            self.store
                .slot_order_arrive(&self.keys, by, pool, config, waiters)
        )
    }

    async fn release(&mut self, by: &OrderCaller, r: &OrderRelease) -> OrderAnswer {
        both!(
            self,
            format!("release {by:?} {r:?}"),
            self.model.release(by, self.now, r),
            self.store.slot_order_release(&self.keys, by, r)
        )
    }

    async fn exchange(&mut self, by: &OrderCaller, all: &OrderExchange) -> OrderAnswer {
        both!(
            self,
            format!("exchange {by:?} {all:?}"),
            self.model.exchange(by, self.now, all),
            self.store.slot_order_exchange(&self.keys, by, all)
        )
    }

    async fn leave(&mut self, by: &OrderCaller, ids: &[u64]) -> OrderAnswer {
        both!(
            self,
            format!("leave {by:?} {ids:?}"),
            self.model.leave(by, self.now, ids),
            self.store.slot_order_leave(&self.keys, by, ids)
        )
    }

    async fn poll(
        &mut self,
        by: &OrderCaller,
        configs: &[(String, OrderConfig)],
        starving: &[String],
    ) -> OrderAnswer {
        self.set_aside(by, configs, starving, &[]).await
    }

    async fn set_aside(
        &mut self,
        by: &OrderCaller,
        configs: &[(String, OrderConfig)],
        starving: &[String],
        aside: &[(String, u64)],
    ) -> OrderAnswer {
        let ms = Duration::from_millis;
        let long: Vec<_> = aside.iter().map(|(m, t)| (m.clone(), ms(*t))).collect();
        both!(
            self,
            format!("poll {by:?} {configs:?} {starving:?} {aside:?}"),
            self.model.poll(by, self.now, configs, starving, 700, aside),
            self.store
                .slot_order_poll(&self.keys, by, configs, starving, ms(700), &long)
        )
    }

    /// The pools that gateways which claim were woken for since the last time.
    async fn woken(&mut self) -> Vec<String> {
        const ALL: &str = "that is all";
        let channel = self.keys.channel.clone();
        if self.claims.is_none() {
            let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap();
            let client = redis::Client::open(url).unwrap();
            let mut pubsub = client.get_async_pubsub().await.unwrap();
            pubsub.subscribe(&channel).await.unwrap();
            self.claims = Some(pubsub);
        }
        let mut conn = self.store.conn.clone();
        let _: () = conn.publish(&channel, ALL).await.unwrap();
        let mut heard = self.claims.as_mut().unwrap().on_message();
        let mut pools = Vec::new();
        loop {
            let pool: String = heard.next().await.unwrap().get_payload().unwrap();
            if pool == ALL {
                return pools;
            }
            pools.push(pool);
        }
    }

    async fn reconcile(
        &mut self,
        by: &OrderCaller,
        holdings: &[PoolHoldings],
        sole: bool,
    ) -> OrderAnswer {
        both!(
            self,
            format!("reconcile {by:?} {holdings:?} {sole}"),
            self.model.reconcile(by, self.now, holdings, sole),
            self.store
                .slot_order_reconcile(&self.keys, by, holdings, sole)
        )
    }

    async fn seed(
        &mut self,
        by: &OrderCaller,
        pool: &str,
        config: &OrderConfig,
        seed: &OrderSeed,
    ) -> OrderAnswer {
        both!(
            self,
            format!("seed {by:?} {pool} {seed:?}"),
            self.model.seed(by, self.now, pool, config, seed),
            self.store
                .slot_order_seed(&self.keys, by, pool, config, seed)
        )
    }

    async fn usage(&mut self, pool: &str, tenants: &[Uuid], keys: &[Uuid]) {
        both!(
            self,
            format!("usage {pool}"),
            self.model.usage(self.now, pool, tenants, keys),
            self.store
                .slot_order_usage(&self.keys, self.algorithm, pool, tenants, keys)
        );
    }

    async fn heartbeat(&mut self, gateway: &str) {
        let beat = both!(
            self,
            format!("heartbeat {gateway}"),
            self.model.heartbeat(gateway, self.algorithm, self.now, TTL),
            self.store.slot_order_heartbeat(
                &self.keys,
                gateway,
                self.algorithm,
                Duration::from_millis(TTL)
            )
        );
        if beat.ordered {
            self.ordered_by = self.algorithm;
        }
    }

    async fn deregister(&mut self, gateway: &str) {
        both!(
            self,
            format!("deregister {gateway}"),
            self.model.deregister(gateway, self.algorithm, self.now),
            self.store
                .slot_order_deregister(&self.keys, gateway, self.algorithm)
        );
    }

    /// A gateway that has not begun with the order claims a slot, with no
    /// limit in its way. Whether it is live.
    async fn claim(&mut self, gateway: &str, pool: &str, who: [Uuid; 2], slots: usize) -> bool {
        self.claim_below(gateway, pool, who, slots, 1_000_000).await
    }

    /// The same with the global ceiling in its way. Whether it got it.
    async fn claim_below(
        &mut self,
        gateway: &str,
        pool: &str,
        who: [Uuid; 2],
        slots: usize,
        ceiling: usize,
    ) -> bool {
        self.set_clock().await;
        let mut conn = self.store.conn.clone();
        let (code, _, _): (i64, i64, i64) = self
            .acquire
            .key(&self.keys.totals)
            .key(self.keys.held(gateway))
            .key(&self.keys.replicas)
            .key(&self.keys.holds)
            .key(&self.keys.order_keys())
            .arg(gateway)
            .arg(pool)
            .arg(who[0].to_string())
            .arg(who[1].to_string())
            .arg(&[1_000_000, ceiling, 0, 0, 1_000])
            .arg(&self.keys.hold_prefix)
            .arg(&self.keys.channel)
            .arg(&["", "0", "0", ""])
            .arg(usize::from(pool.starts_with("b:")))
            .arg(&[slots, 0, 0])
            .invoke_async(&mut conn)
            .await
            .unwrap();
        let m = &mut self.model;
        let got = m.claim_below(gateway, self.now, pool, who, slots, ceiling);
        assert_eq!(code == 1, got, "claim");
        got
    }

    /// It gives it back.
    async fn unclaim(&mut self, gateway: &str, pool: &str, who: [Uuid; 2], slots: usize) {
        self.set_clock().await;
        let mut conn = self.store.conn.clone();
        let _: (i64, i64, i64) = self
            .unclaim
            .key(&self.keys.totals)
            .key(self.keys.held(gateway))
            .key(&self.keys.order_keys())
            .arg(&[pool, &who[0].to_string(), &who[1].to_string()])
            .arg(&self.keys.channel)
            .arg("")
            .arg(slots)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        self.model.unclaim(gateway, pool, who, slots);
    }

    /// The heartbeat of a gateway of the version before the order.
    async fn old_heartbeat(&mut self, gateway: &str) {
        self.set_clock().await;
        let mut conn = self.store.conn.clone();
        let mut call = self.old_heartbeat.prepare_invoke();
        call.key(&self.keys.replicas)
            .key(&self.keys.totals)
            .key(&self.keys.holds)
            .arg(gateway)
            .arg(TTL)
            .arg(&self.keys.held_prefix)
            .arg(&self.keys.channel)
            .arg(&self.keys.hold_prefix);
        let live: usize = call.invoke_async(&mut conn).await.unwrap();
        assert_eq!(live, self.model.old_heartbeat(gateway, self.now, TTL));
    }

    /// Everything kept on both sides is the same, and in Redis every index
    /// and count is what the records say. Returns what is kept.
    async fn compare(&self) -> BTreeSet<String> {
        let redis = self.dumped(self.ordered_by).await;
        let model = self.model.dump(self.now);
        if model != redis {
            let only = |a: &BTreeSet<String>, b: &BTreeSet<String>| {
                a.difference(b).cloned().collect::<Vec<_>>().join("\n  ")
            };
            panic!(
                "only in the model:\n  {}\nonly in Redis:\n  {}",
                only(&model, &redis),
                only(&redis, &model)
            );
        }
        model
    }

    /// What Redis keeps, as [`ClusterOrder::dump`] says it.
    async fn dumped(&self, ordered_by: FairshareAlgorithm) -> BTreeSet<String> {
        self.set_clock().await;
        // A long one, so without the store's timeout.
        let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap();
        let client = redis::Client::open(url).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let keys = &self.keys;
        let left: Vec<String> = self
            .dump
            .key(&keys.replicas)
            .key(&keys.ordering)
            .key(&keys.totals)
            .key(&keys.holds)
            .key(&keys.recent)
            .key(&keys.chain)
            .key(&keys.lines)
            .arg(&keys.order_prefix)
            .arg(&keys.held_prefix)
            .arg(&keys.hold_prefix)
            .arg(&keys.test_clock)
            .arg(if ordered_by == H { "h" } else { "w" })
            .arg("")
            .arg(0)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        left.into_iter().collect()
    }

    async fn drop_keys(&self) {
        let mut conn = self.store.conn.clone();
        let all: Vec<String> = conn
            .keys(format!("{}*", self.keys.order_prefix))
            .await
            .unwrap();
        for some in all.chunks(1_000) {
            let _: () = conn.del(some).await.unwrap();
        }
    }
}

struct Person {
    group: usize,
    tenant: Uuid,
    key: Uuid,
    weights: [i64; 3],
    caps: [usize; 2],
}

struct Asked {
    pool: String,
    waiter: OrderWaiter,
    arrived: u64,
}

struct Running {
    grant: OrderGrant,
    hold: Option<String>,
    arrived: u64,
}

#[derive(Default)]
struct Gateway {
    epoch: u64,
    line: u64,
    gone: bool,
    waiting: BTreeMap<u64, Asked>,
    running: Vec<Running>,
}

/// Gateways that call as real ones do, more or less.
struct Fleet {
    both: Both,
    dice: Dice,
    names: Vec<String>,
    gateways: Vec<Gateway>,
    people: Vec<Person>,
    pools: Vec<&'static str>,
    configs: HashMap<&'static str, OrderConfig>,
    last_id: u64,
    listening: BTreeMap<String, redis::aio::PubSub>,
    /// Those that a gateway which listens has coming, by offer.
    pokes: BTreeMap<String, Vec<u64>>,
    old_until: u64,
    /// There is room for nearly everyone, so mostly nobody waits.
    quiet: bool,
    /// Half of the calls say several things at once.
    exchanges: bool,
    ended: Option<(usize, OrderRelease)>,
    /// Slots that gateways have claimed without the order.
    claimed: Vec<(String, &'static str, [Uuid; 2], usize)>,
    /// What happened, to see that the test reaches everything.
    seen: BTreeMap<&'static str, usize>,
}

fn uuid(dice: &mut Dice) -> Uuid {
    let half = |dice: &mut Dice| u128::from(dice.roll(1 << 32) << 32 | dice.roll(1 << 32));
    Uuid::from_u128(half(dice) << 64 | half(dice))
}

impl Fleet {
    async fn new(store: RedisStore, seed: u64) -> Self {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let algorithm = if dice.percent(70) { H } else { W };
        let both = Both::new(store, algorithm).await;
        let first = dice.roll(5) as usize;
        let names: Vec<String> = (0..1 + dice.roll(4) as usize)
            .map(|i| GATEWAYS[(first + i) % 5].to_string())
            .collect();
        let tenants = dice.one(&[2, 6, 6, 15, 60]);
        let mut people = Vec::new();
        for _ in 0..tenants {
            let tenant = uuid(&mut dice);
            let (group, weight) = (dice.roll(5) as usize, 1 + dice.roll(9) as i64);
            let cap = dice.one(&[0, 0, 0, 1, 3]);
            for _ in 0..1 + dice.roll(3) {
                people.push(Person {
                    group,
                    tenant,
                    key: uuid(&mut dice),
                    weights: [1 + group as i64 * 3, weight, 1 + dice.roll(4) as i64],
                    caps: [cap, dice.one(&[0, 0, 0, 1, 2])],
                });
            }
        }
        let some = 1 + dice.roll(POOLS.len() as u64) as usize;
        let mut fleet = Fleet {
            both,
            gateways: names.iter().map(|_| Gateway::default()).collect(),
            names,
            people,
            pools: POOLS[..some].to_vec(),
            configs: HashMap::new(),
            last_id: 0,
            listening: BTreeMap::new(),
            pokes: BTreeMap::new(),
            old_until: 0,
            quiet: false,
            exchanges: false,
            ended: None,
            claimed: Vec::new(),
            seen: BTreeMap::new(),
            dice,
        };
        for pool in POOLS {
            fleet.new_config(pool);
        }
        for i in 0..fleet.names.len() {
            fleet.both.heartbeat(&fleet.names[i].clone()).await;
        }
        fleet
    }

    fn new_config(&mut self, pool: &'static str) {
        let d = &mut self.dice;
        if self.quiet {
            let cap = d.one(&[0, 5, 12, 12, 1_000, 1_000, 1_000, 1_000]);
            let config = OrderConfig {
                cap,
                model_cap: cap,
                floor: 0,
                global_cap: d.one(&[8, 1_000, 1_000]),
                global_share: 1_000,
            };
            self.configs.insert(pool, config);
            return;
        }
        let cap = d.one(&[1, 2, 4, 8, 20]);
        let model_cap = cap + d.roll(3) as usize;
        let config = OrderConfig {
            cap,
            model_cap,
            floor: d.roll(3) as usize,
            global_cap: d.one(&[3, 10, 1_000, 1_000]),
            global_share: d.one(&[2, 8, 1_000]),
        };
        self.configs.insert(pool, config);
    }

    fn saw(&mut self, what: &'static str) {
        *self.seen.entry(what).or_default() += 1;
    }

    fn by(&self, g: usize) -> OrderCaller {
        self.both.by(&self.names[g], self.gateways[g].epoch)
    }

    async fn beat(&mut self, gateway: &str) {
        self.both.heartbeat(gateway).await;
        self.count_pokes();
    }

    fn count_pokes(&mut self) {
        for (name, turn) in self.both.model.take_pokes() {
            if self.listening.contains_key(&name) {
                self.pokes.entry(name).or_default().push(turn);
            }
        }
    }

    async fn after(&mut self, g: usize, answer: OrderAnswer) {
        self.count_pokes();
        match answer {
            Ok(reply) => {
                self.both.ordered_by = self.both.algorithm;
                let gateway = &mut self.gateways[g];
                gateway.line = reply.line;
                let n = reply.grants.len();
                for grant in reply.grants {
                    let asked = gateway.waiting.remove(&grant.id);
                    let (hold, arrived) = asked.map_or((None, 0), |a| (a.waiter.hold, a.arrived));
                    gateway.running.push(Running {
                        grant,
                        hold,
                        arrived,
                    });
                }
                if n > 1 {
                    self.saw("several grants");
                }
                if reply.more {
                    self.saw("more");
                }
                if reply.mute_ms > 0 {
                    self.saw("mute");
                }
            }
            Err(OrderRefusal::NotLive) => {
                self.saw("not live");
                self.beat(&self.names[g].clone()).await;
            }
            Err(OrderRefusal::OldGateway) => self.saw("old gateway"),
            Err(OrderRefusal::StartOver) => self.report(g, false).await,
        }
    }

    async fn report(&mut self, g: usize, sole: bool) {
        let gateway = &mut self.gateways[g];
        gateway.epoch += 1;
        if self.dice.percent(5) {
            // It has forgotten some of what it runs.
            gateway.running.truncate(3);
        }
        let mut pools: BTreeMap<String, PoolHoldings> = BTreeMap::new();
        for r in &gateway.running {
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
        let holdings: Vec<PoolHoldings> = pools.into_values().collect();
        let by = self.by(g);
        let answer = self.both.reconcile(&by, &holdings, sole).await;
        self.saw("report");
        if let Ok(reply) = &answer {
            if reply.line == 0 {
                self.saw("order over");
                self.gateways[g].line = 0;
                return;
            }
        }
        if answer != Err(OrderRefusal::StartOver) {
            Box::pin(self.after(g, answer)).await;
        }
    }

    fn waiter(&mut self, p: usize) -> OrderWaiter {
        self.last_id += 1;
        if self.dice.percent(if self.quiet { 10 } else { 2 }) {
            // Somebody changed a weight, a cap, a group or an owner.
            let (person, d) = (&mut self.people[p], &mut self.dice);
            match d.roll(4) {
                0 => person.weights[d.roll(3) as usize] = 1 + d.roll(12) as i64,
                1 => person.caps[d.roll(2) as usize] = d.roll(3) as usize,
                2 => person.group = d.roll(5) as usize,
                _ => {
                    let to = d.roll(self.people.len() as u64) as usize;
                    self.people[p].tenant = self.people[to].tenant;
                }
            }
        }
        let (person, d) = (&self.people[p], &mut self.dice);
        OrderWaiter {
            id: self.last_id,
            line: 0,
            age_ms: if d.percent(20) { d.roll(3_000) } else { 0 },
            cost: d.cost(),
            slots: if d.percent(10) {
                1 + d.roll(4) as usize
            } else {
                1
            },
            group: GROUPS[person.group].into(),
            group_weight: person.weights[0],
            tenant: person.tenant,
            tenant_weight: person.weights[1],
            tenant_cap: person.caps[0],
            key: person.key,
            key_weight: person.weights[2],
            key_cap: person.caps[1],
            hold: d
                .percent(if self.quiet { 4 } else { 40 })
                .then(|| format!("S|{}|{}", person.key.simple(), d.roll(2))),
        }
    }

    /// Requests for `pool` at gateway `g`.
    fn arrivals(&mut self, g: usize, pool: &'static str) -> Vec<OrderWaiter> {
        let line = self.gateways[g].line;
        let now = self.both.now;
        // Those of an old line again, else new ones.
        let old = self.gateways[g].waiting.iter();
        let old = old.filter(|(_, a)| a.waiter.line != line && a.pool == pool);
        let old: Vec<u64> = old.map(|(id, _)| *id).take(5).collect();
        let mut waiters = Vec::new();
        if !old.is_empty() && self.dice.percent(80) {
            self.saw("again");
            for id in old {
                let asked = &self.gateways[g].waiting[&id];
                let mut w = asked.waiter.clone();
                w.age_ms = now - asked.arrived;
                waiters.push(w);
            }
        } else {
            let some = if self.quiet { 1 } else { 3 };
            for _ in 0..1 + self.dice.roll(some) {
                let p = self.dice.roll(self.people.len() as u64) as usize;
                waiters.push(self.waiter(p));
            }
        }
        if self.dice.percent(3) {
            self.new_config(pool);
        }
        waiters
    }

    /// They have been sent, with this answer.
    fn sent(
        &mut self,
        g: usize,
        pool: &'static str,
        waiters: Vec<OrderWaiter>,
        answer: &OrderAnswer,
    ) {
        let now = self.both.now;
        for w in waiters {
            let known = self.gateways[g].waiting.get(&w.id).map(|a| a.arrived);
            let mut waiter = w.clone();
            waiter.line = answer.as_ref().map_or(0, |reply| reply.line);
            let asked = Asked {
                pool: pool.into(),
                arrived: known.unwrap_or(now - w.age_ms),
                waiter,
            };
            self.gateways[g].waiting.insert(w.id, asked);
        }
    }

    async fn arrive(&mut self, g: usize) {
        let pool = self.dice.one(&self.pools);
        let waiters = self.arrivals(g, pool);
        let (by, config) = (self.by(g), self.configs[pool].clone());
        let answer = self.both.arrive(&by, pool, &config, &waiters).await;
        self.sent(g, pool, waiters, &answer);
        self.after(g, answer).await;
    }

    /// One that runs at gateway `g` ends.
    fn ending(&mut self, g: usize) -> Option<OrderRelease> {
        let running = &mut self.gateways[g].running;
        if running.is_empty() {
            return None;
        }
        let r = running.swap_remove(self.dice.roll(running.len() as u64) as usize);
        let d = &mut self.dice;
        let held_ms = d.roll(1 << 24) as f64 / 1.0e3;
        let end = match d.roll(10) {
            0 => OrderEnd::Undo,
            1 => OrderEnd::Pardon { held_ms },
            _ => OrderEnd::Settle {
                held_ms: if d.percent(3) { 0.0 } else { held_ms },
                cost: d.cost(),
            },
        };
        let hold = r.hold.filter(|_| d.percent(90)).map(|id| SlotHold {
            id,
            ttl: Duration::from_millis(100 + d.roll(2_000)),
            max_held: d.roll(4) as usize,
            arrived_ago: Duration::from_millis(self.both.now - r.arrived),
            remember: Duration::from_millis(d.one(&[1_000, 60_000, 60_000])),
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

    async fn release(&mut self, g: usize) {
        let Some(release) = self.ending(g) else {
            return;
        };
        let next = release.hold.clone();
        let by = self.by(g);
        let answer = self.both.release(&by, &release).await;
        self.ended = Some((g, release.clone()));
        if let (Ok(reply), Some(hold)) = (&answer, &next) {
            let waiting = |grant: &OrderGrant| self.gateways[g].waiting.get(&grant.id);
            let mut holds = reply.grants.iter().filter_map(waiting);
            if holds.any(|a| a.waiter.hold.as_ref() == Some(&hold.id)) {
                self.saw("passed on");
            }
        }
        self.after(g, answer).await;
        // The session's next step, at this gateway or another.
        if let Some(hold) = next.filter(|_| self.dice.percent(70)) {
            let g = self.dice.roll(self.gateways.len() as u64) as usize;
            let Some(p) = self.people.iter().position(|p| p.key == release.key) else {
                return;
            };
            self.both.now += self.dice.roll(50);
            let mut w = self.waiter(p);
            (w.hold, w.slots, w.age_ms) = (Some(hold.id), 1, 0);
            let pool = POOLS.into_iter().find(|p| *p == release.pool).unwrap();
            let (by, config) = (self.by(g), self.configs[pool].clone());
            let answer = self.both.arrive(&by, pool, &config, &[w.clone()]).await;
            w.line = answer.as_ref().map_or(0, |reply| reply.line);
            let asked = Asked {
                pool: pool.into(),
                arrived: self.both.now,
                waiter: w,
            };
            self.gateways[g].waiting.insert(asked.waiter.id, asked);
            self.after(g, answer).await;
        }
    }

    async fn poll(&mut self, g: usize) {
        let mut configs = Vec::new();
        if self.dice.percent(10) {
            let pool = self.dice.one(&self.pools);
            self.new_config(pool);
            configs.push((pool.to_string(), self.configs[pool].clone()));
        }
        let mut starving = Vec::new();
        if self.dice.percent(10) {
            starving.push(self.dice.one(&self.pools).to_string());
        }
        let mut aside = Vec::new();
        if self.dice.percent(8) {
            let name = match self.dice.roll(12) {
                0 => ALL_ASIDE.to_string(),
                _ => aside_name(self.dice.one(&POOLS)),
            };
            aside.push((name, self.dice.one(&[1, 90, 700, 700, 6_000])));
            self.saw("set aside");
        }
        let by = self.by(g);
        let answer = self.both.set_aside(&by, &configs, &starving, &aside).await;
        self.after(g, answer).await;
    }

    /// Some that wait at gateway `g` and give up.
    fn leaving(&mut self, g: usize) -> Vec<u64> {
        let ids: Vec<u64> = self.gateways[g].waiting.keys().copied().collect();
        let some = 1 + self.dice.roll(3);
        let some = some.min(ids.len() as u64);
        (0..some).map(|_| self.dice.one(&ids)).collect()
    }

    /// Several things at once, of any kind and for any pools.
    async fn exchange(&mut self, g: usize) {
        let mut all = OrderExchange::default();
        for _ in 0..self.dice.roll(6) {
            all.ended.extend(self.ending(g));
        }
        if self.dice.percent(20) {
            all.gone = self.leaving(g);
        }
        let mut pools = Vec::new();
        for _ in 0..self.dice.roll(3) {
            let pool = self.dice.one(&self.pools);
            if pools.contains(&pool) {
                continue;
            }
            pools.push(pool);
            let mut waiters = self.arrivals(g, pool);
            // Some are the next steps of what has just ended.
            for w in &mut waiters {
                let ended = all
                    .ended
                    .iter()
                    .find(|r| r.key == w.key && r.hold.is_some());
                if let Some(hold) = ended.and_then(|r| r.hold.as_ref()) {
                    (w.hold, w.slots) = (Some(hold.id.clone()), 1);
                }
            }
            all.arrived.push(OrderArrivals {
                pool: pool.into(),
                config: self.configs[pool].clone(),
                waiters,
            });
        }
        let kinds = [all.ended.len(), all.gone.len(), all.arrived.len()];
        if kinds.iter().filter(|n| **n > 0).count() > 1 {
            self.saw("several kinds");
        }
        if all.ended.len() > 1 {
            self.saw("several ended");
        }
        let held = all.ended.iter().filter(|r| r.hold.is_some()).count();
        if held > 1 {
            self.saw("several sessions");
        }
        let by = self.by(g);
        let answer = self.both.exchange(&by, &all).await;
        for id in &all.gone {
            self.gateways[g].waiting.remove(id);
        }
        for (pool, a) in pools.into_iter().zip(all.arrived) {
            self.sent(g, pool, a.waiters, &answer);
        }
        self.after(g, answer).await;
    }

    async fn leave(&mut self, g: usize) {
        let gone = self.leaving(g);
        let by = self.by(g);
        let answer = self.both.leave(&by, &gone).await;
        for id in gone {
            self.gateways[g].waiting.remove(&id);
        }
        self.after(g, answer).await;
    }

    /// The gateway claims a slot without the order, or gives one back.
    async fn claim(&mut self, g: usize) {
        if !self.claimed.is_empty() && self.dice.percent(50) {
            let at = self.dice.roll(self.claimed.len() as u64) as usize;
            let (gateway, pool, who, slots) = self.claimed.swap_remove(at);
            self.both.unclaim(&gateway, pool, who, slots).await;
            return self.saw("given back");
        }
        let (pool, person) = (
            self.dice.one(&self.pools),
            self.dice.roll(self.people.len() as u64),
        );
        let who = [
            self.people[person as usize].tenant,
            self.people[person as usize].key,
        ];
        let slots = if pool.starts_with("b:") {
            1 + self.dice.roll(3) as usize
        } else {
            1
        };
        let name = self.names[g].clone();
        let ceiling = self.dice.one(&[3, 10, 1_000_000, 1_000_000]);
        let both = &mut self.both;
        if both.claim_below(&name, pool, who, slots, ceiling).await {
            self.claimed.push((name, pool, who, slots));
            self.saw("claimed");
        } else {
            self.saw("no claim");
        }
    }

    async fn seed(&mut self, g: usize) {
        let pool = self.dice.one(&self.pools);
        let mut seed = OrderSeed::default();
        for (i, name) in GROUPS.iter().enumerate() {
            if self.dice.percent(70) {
                let lead = self.dice.cost();
                seed.groups.push(SeedGroup {
                    name: name.to_string(),
                    weight: 1 + i as i64 * 3,
                    lead,
                });
            }
        }
        for p in &self.people {
            let lead = if self.dice.percent(30) {
                0.0
            } else {
                self.dice.cost()
            };
            if seed.tenants.iter().all(|t| t.id != p.tenant) {
                seed.tenants.push(SeedTenant {
                    id: p.tenant,
                    group: GROUPS[p.group].into(),
                    weight: p.weights[1],
                    cap: p.caps[0],
                    lead,
                });
            }
            seed.keys.push(SeedKey {
                id: p.key,
                tenant: p.tenant,
                weight: p.weights[2],
                cap: p.caps[1],
                lead: self.dice.cost(),
            });
        }
        let (by, config) = (self.by(g), self.configs[pool].clone());
        let answer = self.both.seed(&by, pool, &config, &seed).await;
        if matches!(&answer, Ok(reply) if reply.seeded.unwrap().1) {
            self.saw("seed taken");
        }
        self.after(g, answer).await;
    }

    async fn listen(&mut self, g: usize) {
        self.count_pokes();
        let name = self.names[g].clone();
        if let Some(pubsub) = self.listening.remove(&name) {
            self.heard(&name, pubsub).await;
            self.both.model.set_listening(&name, false);
            return;
        }
        let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap();
        let client = redis::Client::open(url).unwrap();
        let mut pubsub = client.get_async_pubsub().await.unwrap();
        let channel = self.both.keys.poke_channel(&name);
        pubsub.subscribe(channel).await.unwrap();
        self.both.model.set_listening(&name, true);
        self.listening.insert(name, pubsub);
    }

    /// Stop listening: every poke has come, and none too many.
    async fn heard(&mut self, name: &str, mut pubsub: redis::aio::PubSub) {
        for turn in self.pokes.remove(name).unwrap_or_default() {
            let next = pubsub.on_message().next().await.expect("a poke");
            assert_eq!(next.get_payload::<String>().unwrap(), turn.to_string());
        }
        let channel = self.both.keys.poke_channel(name);
        pubsub.unsubscribe(channel).await.unwrap();
        let mut rest = pubsub.into_on_message();
        let more = tokio::time::timeout(Duration::from_millis(1), rest.next()).await;
        assert!(more.is_err(), "poked for nothing");
        drop(rest);
        // The server has seen the connection close.
        let channel = self.both.keys.poke_channel(name);
        let mut conn = self.both.store.conn.clone();
        loop {
            let left: (String, i64) = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(&channel)
                .query_async(&mut conn)
                .await
                .unwrap();
            if left.1 == 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    /// Compare, and note what there was to compare.
    async fn compare(&mut self) {
        let kept = self.both.compare().await;
        for (what, starts, has) in [
            ("at the ceiling", "shared", "interactive=[\""),
            ("background at the ceiling", "shared", "background=[\""),
            ("lines to sweep", "shared", "|"),
            ("left for later", "shared", "due=[\""),
            ("offers", "offer ", ""),
            ("holds", "held-by-hold S", ""),
            ("tickets", "ticket", ""),
            ("starving", "starving", ""),
            ("claims wait", "claims", "wait="),
            ("claims passed over", "claims", "passed="),
            ("quiet tenants", "tenant", " true"),
            ("idle keys", "key", " idle"),
            ("held keys", "key", " held"),
        ] {
            let is = |line: &&String| line.starts_with(starts) && line.contains(has);
            if kept.iter().any(|line| is(&line)) {
                self.saw(what);
            }
        }
    }

    async fn step(&mut self) {
        let pause = match self.dice.roll(400) {
            0 => 16_000,
            1..=3 => 4_000,
            4..=20 => self.dice.roll(700),
            _ => self.dice.roll(12),
        };
        self.both.now += pause;
        let g = self.dice.roll(self.names.len() as u64) as usize;
        if self.gateways[g].gone {
            if self.dice.percent(20) {
                self.gateways[g].gone = false;
                self.beat(&self.names[g].clone()).await;
            }
            return;
        }
        if self.exchanges && self.dice.percent(50) {
            return self.exchange(g).await;
        }
        // Where models are set aside, more of them claim.
        if self.both.model.sets_aside() && self.dice.percent(15) {
            return self.claim(g).await;
        }
        match self.dice.roll(1_020) {
            1_000.. => self.claim(g).await,
            0..=379 => self.arrive(g).await,
            380..=719 => self.release(g).await,
            720..=859 => self.poll(g).await,
            860..=909 => self.leave(g).await,
            910..=959 => self.beat(&self.names[g].clone()).await,
            960..=969 => self.report(g, false).await,
            970..=972 => self.report(g, true).await,
            973..=979 => self.seed(g).await,
            980..=989 => {
                let pool = self.dice.one(&self.pools);
                let tenants: Vec<Uuid> = self.people.iter().map(|p| p.tenant).collect();
                let keys: Vec<Uuid> = self.people.iter().map(|p| p.key).collect();
                self.both.usage(pool, &tenants, &keys).await;
            }
            990..=994 => self.listen(g).await,
            995 => {
                // A call that was on its way while the gateway started over.
                let mut by = self.by(g);
                by.epoch = by.epoch.wrapping_sub(1);
                let answer = self.both.leave(&by, &[]).await;
                assert!(answer.is_err());
            }
            996 | 997 => {
                self.both.deregister(&self.names[g].clone()).await;
                self.count_pokes();
                self.gateways[g] = Gateway {
                    epoch: self.gateways[g].epoch,
                    gone: true,
                    ..Gateway::default()
                };
            }
            998 => {
                self.both.old_heartbeat("an-old-one").await;
                self.saw("old heartbeat");
                self.old_until = self.both.now + TTL;
            }
            _ => {
                // The operator changes the algorithm, everywhere at once.
                if self.dice.percent(30) {
                    self.both.algorithm = if self.both.algorithm == H { W } else { H };
                    for name in self.names.clone() {
                        self.beat(&name).await;
                    }
                }
            }
        }
    }

    /// Requests come and go one by one, and hardly any has to wait.
    async fn quiet_step(&mut self) {
        self.both.now += match self.dice.roll(100) {
            0 => 700,
            _ => self.dice.roll(12),
        };
        let g = self.dice.roll(self.names.len() as u64) as usize;
        let running: usize = self.gateways.iter().map(|g| g.running.len()).sum();
        if self.gateways.iter().all(|g| g.waiting.is_empty()) {
            self.saw("nobody waits");
        }
        if running == 0 {
            self.saw("nobody runs");
        }
        if !self.gateways[g].waiting.is_empty() && self.dice.percent(60) {
            return self.leave(g).await;
        }
        if self.exchanges && self.dice.percent(50) {
            return self.exchange(g).await;
        }
        match self.dice.roll(100) {
            0..=2 => {
                for name in self.names.clone() {
                    self.beat(&name).await;
                }
            }
            3 => self.poll(g).await,
            _ if self.both.model.sets_aside() && self.dice.percent(15) => self.claim(g).await,
            4 => match self.dice.roll(10) {
                0..=2 => self.seed(g).await,
                3..=5 => self.report(g, false).await,
                6 => {
                    self.both.algorithm = if self.both.algorithm == H { W } else { H };
                    for name in self.names.clone() {
                        self.beat(&name).await;
                    }
                }
                _ => {
                    // Its answer was lost, so it is sent again.
                    if let Some((g, release)) = self.ended.clone() {
                        let answer = self.both.release(&self.by(g), &release).await;
                        self.after(g, answer).await;
                    }
                }
            },
            _ if self.dice.roll(14) >= running as u64 => self.arrive(g).await,
            _ => self.release(g).await,
        }
    }

    /// Everyone goes home. Nothing is left but what is kept on purpose.
    async fn drain(&mut self) {
        self.both.now = self.both.now.max(self.old_until) + 1;
        for (gateway, pool, who, slots) in std::mem::take(&mut self.claimed) {
            self.both.unclaim(&gateway, pool, who, slots).await;
        }
        for g in 0..self.names.len() {
            self.gateways[g].gone = false;
            self.beat(&self.names[g].clone()).await;
        }
        for _ in 0..1_000 {
            let mut idle = true;
            for g in 0..self.names.len() {
                let ids: Vec<u64> = self.gateways[g].waiting.keys().copied().collect();
                if !ids.is_empty() {
                    idle = false;
                    let by = self.by(g);
                    let answer = self.both.leave(&by, &ids).await;
                    if answer.is_ok() {
                        self.gateways[g].waiting.clear();
                    }
                    self.after(g, answer).await;
                }
                if !self.gateways[g].running.is_empty() {
                    idle = false;
                    let n = self.gateways[g].running.len();
                    for r in self.gateways[g].running.iter_mut() {
                        r.hold = None;
                    }
                    for _ in 0..n {
                        self.release(g).await;
                    }
                }
            }
            if idle {
                break;
            }
        }
        self.both.now += 5_000;
        for _ in 0..3 {
            for name in self.names.clone() {
                self.beat(&name).await;
            }
        }
        self.both.compare().await;
        for name in self.names.clone() {
            self.both.deregister(&name).await;
            self.count_pokes();
        }
        self.both.compare().await;
        let mut conn = self.both.store.conn.clone();
        let prefix = &self.both.keys.order_prefix;
        // Marks of claims that waited, until the next one looks.
        let marks: Vec<String> = conn.hkeys(&self.both.keys.totals).await.unwrap();
        assert!(marks.iter().all(|m| m.starts_with('w')), "{marks:?}");
        let _: () = conn.del(&self.both.keys.totals).await.unwrap();
        let left: Vec<String> = conn.keys(format!("{prefix}*")).await.unwrap();
        for key in left {
            let name = key.strip_prefix(prefix).unwrap();
            let kept = ["clock", "lines", "prices", "recent", "chain"];
            assert!(kept.contains(&name), "{name} is left");
        }
        self.count_pokes();
        for (name, pubsub) in std::mem::take(&mut self.listening) {
            self.heard(&name, pubsub).await;
        }
    }
}

/// From the environment (`OBLETH_TEST_` and the name), for a longer run than
/// CI's.
fn size(name: &str, otherwise: u64) -> u64 {
    let set = std::env::var(format!("OBLETH_TEST_{name}"))
        .ok()
        .and_then(|n| n.parse().ok());
    set.unwrap_or(otherwise)
}

/// Random histories, half of the calls with several things to say
/// (`exchanges`) or none; what they came by. One kind after the other: other
/// tests of slots that last for some 100 ms share this Redis.
async fn histories(exchanges: bool) -> BTreeMap<&'static str, usize> {
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = TURN.lock().await;
    let seeds = size("ORDER_SEEDS", if exchanges { 8 } else { 24 });
    let calls = size("ORDER_CALLS", 600);
    let first = size("ORDER_FIRST_SEED", 0);
    // 1 to find the call after which the two are no longer the same.
    let every = size("ORDER_COMPARE", 50);
    let mut tasks = futures_util::stream::iter(first..first + seeds)
        .map(|seed| {
            let run = tokio::spawn(async move {
                // Each its own connection.
                let store = test_store().await.unwrap();
                let mut fleet = Fleet::new(store, seed).await;
                fleet.exchanges = exchanges;
                for call in 0..calls {
                    fleet.step().await;
                    if call % every == every - 1 {
                        fleet.compare().await;
                    }
                }
                fleet.drain().await;
                fleet.both.drop_keys().await;
                fleet.seen
            });
            async move { (seed, run.await) }
        })
        .buffer_unordered(8);
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    while let Some((seed, done)) = tasks.next().await {
        for (what, n) in done.unwrap_or_else(|_| panic!("seed {seed} failed")) {
            *seen.entry(what).or_default() += n;
        }
    }
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_scripts_do_what_the_model_does() {
    if test_store().await.is_none() {
        return;
    }
    let seen = histories(false).await;
    println!("{seen:?}");
    for what in [
        "again",
        "at the ceiling",
        "background at the ceiling",
        "claimed",
        "claims passed over",
        "claims wait",
        "given back",
        "held keys",
        "holds",
        "idle keys",
        "lines to sweep",
        "mute",
        "not live",
        "offers",
        "old gateway",
        "passed on",
        "quiet tenants",
        "report",
        "seed taken",
        "set aside",
        "several grants",
        "starving",
        "tickets",
    ] {
        assert!(seen.contains_key(what), "no {what} in the whole run");
    }
}

/// The same with what ended, who has gone and who came in one call.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_scripts_do_what_the_model_does_with_all_in_one_call() {
    if test_store().await.is_none() {
        return;
    }
    let seen = histories(true).await;
    println!("{seen:?}");
    for what in [
        "at the ceiling",
        "background at the ceiling",
        "claimed",
        "holds",
        "offers",
        "old gateway",
        "quiet tenants",
        "several ended",
        "several grants",
        "several kinds",
        "several sessions",
        "starving",
    ] {
        assert!(seen.contains_key(what), "no {what} in the whole run");
    }
}

/// Histories of the usual case, for which there is a short way: room, and
/// nobody waits. Some of the calls say several things, if `exchanges`.
async fn quiet_histories(exchanges: bool) {
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = TURN.lock().await;
    let seeds = size("ORDER_SEEDS", if exchanges { 8 } else { 24 });
    let calls = size("ORDER_CALLS", 600);
    let first = size("ORDER_FIRST_SEED", 0);
    let mut tasks = futures_util::stream::iter(first..first + seeds)
        .map(|seed| {
            let run = tokio::spawn(async move {
                let store = test_store().await.unwrap();
                let mut fleet = Fleet::new(store, seed).await;
                fleet.quiet = true;
                fleet.exchanges = exchanges;
                fleet.pools = vec![fleet.dice.one(&[POOLS[0], "u"])];
                fleet.new_config(fleet.pools[0]);
                for call in 0..calls {
                    fleet.quiet_step().await;
                    if call % 25 == 24 {
                        fleet.compare().await;
                    }
                }
                fleet.drain().await;
                fleet.both.drop_keys().await;
                fleet.seen
            });
            async move { (seed, run.await) }
        })
        .buffer_unordered(8);
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    while let Some((seed, done)) = tasks.next().await {
        for (what, n) in done.unwrap_or_else(|_| panic!("seed {seed} failed")) {
            *seen.entry(what).or_default() += n;
        }
    }
    println!("{seen:?}");
    assert!(seen["nobody waits"] as u64 > seeds * calls / 3);
    for what in ["nobody runs", "idle keys", "quiet tenants"] {
        assert!(seen.contains_key(what), "no {what} in the whole run");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_scripts_do_what_the_model_does_when_nobody_waits() {
    if test_store().await.is_some() {
        quiet_histories(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_scripts_do_what_the_model_does_when_nobody_waits_all_in_one_call() {
    if test_store().await.is_some() {
        quiet_histories(true).await;
    }
}

/// Nobody waits either while many come once: the most that are remembered are
/// as many on both sides.
#[tokio::test]
async fn many_that_come_once_are_not_all_remembered() {
    let Some(store) = test_store().await else {
        return;
    };
    let (mut both, mut dice) = (Both::new(store, H).await, Dice(3));
    both.heartbeat("gw-a").await;
    let by = both.by("gw-a", 1);
    both.reconcile(&by, &[], false).await.unwrap();
    let config = OrderConfig {
        cap: 50,
        model_cap: 50,
        global_cap: 5_000,
        global_share: 5_000,
        ..OrderConfig::default()
    };
    // The first one stays.
    for i in 0..620 {
        both.now += dice.roll(5);
        let mut waiter = measured(i + 1, u128::from(i) * 5 + 1, &mut dice);
        waiter.cost = 1e6 + dice.cost();
        let reply = both.arrive(&by, "m:x", &config, &[waiter]).await;
        let grant = reply.unwrap().grants.remove(0);
        if i > 0 {
            both.release(&by, &settled(grant)).await.unwrap();
        }
        if i % 100 == 0 {
            both.compare().await;
        }
    }
    let kept = both.compare().await;
    let quiet = kept
        .iter()
        .filter(|line| line.starts_with("tenant") && line.contains(" true"));
    // Of 512 and one more 64 go at once.
    assert!((449..=512).contains(&quiet.count()));
    both.drop_keys().await;
}

/// The switch is turned off while the order is in use: the gateways that claim
/// from then on note what they change for an order that does not come back. Past
/// a limit there is one mark in place of the notes, and whoever takes the order
/// up again starts anew.
#[tokio::test]
async fn an_order_nobody_follows_any_more_is_not_told_without_end() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut dice = Dice(11);
    let mut both = Both::new(store, H).await;
    both.heartbeat("gw-a").await;
    let by = both.by("gw-a", 1);
    both.reconcile(&by, &[], false).await.unwrap();
    let config = OrderConfig {
        cap: 50,
        model_cap: 50,
        global_cap: 5_000,
        global_share: 5_000,
        ..OrderConfig::default()
    };
    let waiter = measured(1, 1, &mut dice);
    let reply = both.arrive(&by, "m:x", &config, &[waiter]).await;
    assert_eq!(reply.unwrap().grants.len(), 1);

    // Another without the order comes, and the first is gone.
    both.old_heartbeat("gw-b").await;
    both.heartbeat("gw-a").await;
    both.deregister("gw-a").await;
    let mut conn = both.store.conn.clone();
    let outside = both.keys.order_keys()[2].clone();
    let mut most = 0;
    for _ in 0..3_000 {
        let who = [uuid(&mut dice), uuid(&mut dice)];
        assert!(both.claim("gw-b", "m:x", who, 1).await);
        both.unclaim("gw-b", "m:x", who, 1).await;
        let noted: usize = conn.zcard(&outside).await.unwrap();
        most = most.max(noted);
    }
    assert!(most <= 1_000, "{most} changes noted for nobody");
    both.compare().await;

    // The switch is on again: an order that knows nothing of before.
    let who = [uuid(&mut dice), uuid(&mut dice)];
    assert!(both.claim("gw-b", "m:x", who, 1).await);
    both.now += TTL + 1;
    both.heartbeat("gw-c").await;
    both.compare().await;
    let by = both.by("gw-c", 1);
    both.reconcile(&by, &[], false).await.unwrap();
    let waiter = measured(2, 2, &mut dice);
    let reply = both.arrive(&by, "m:x", &config, &[waiter]).await;
    assert_eq!(reply.unwrap().grants.len(), 1);
    // And it is told of changes as before.
    assert!(both.claim("gw-c", "m:x", who, 1).await);
    let noted: usize = conn.zcard(&outside).await.unwrap();
    assert_eq!(noted, 2);
    both.heartbeat("gw-c").await;
    let kept = both.compare().await;
    assert!(!kept.iter().any(|line| line.starts_with("outside")));
    both.drop_keys().await;
}

/// Call a script of the order for `gw-a` with what it takes itself.
async fn call_order(
    script: &redis::Script,
    mut conn: redis::aio::ConnectionManager,
    keys: &SlotKeys,
    algorithm: FairshareAlgorithm,
    rest: &[String],
) -> redis::RedisResult<Vec<String>> {
    let mut call = script.prepare_invoke();
    for key in [
        &keys.replicas,
        &keys.ordering,
        &keys.totals,
        &keys.holds,
        &keys.recent,
        &keys.chain,
        &keys.lines,
    ] {
        call.key(key);
    }
    call.arg(&[&keys.order_prefix, &keys.held_prefix, &keys.hold_prefix])
        .arg(&keys.test_clock)
        .arg(if algorithm == H { "h" } else { "w" })
        .arg("gw-a")
        .arg(1)
        .arg(&keys.channel)
        .arg(rest);
    let reply: Vec<redis::Value> = call.invoke_async(&mut conn).await?;
    let text = |value| match value {
        redis::Value::Int(n) => Ok(n.to_string()),
        other => redis::from_redis_value(&other),
    };
    reply.into_iter().map(text).collect()
}

/// With room and nobody in line neither an arrival nor the end of a request
/// goes the long way, nor do several in one call: here that is an error.
#[tokio::test]
async fn with_room_the_way_is_short() {
    let Some(store) = test_store().await else {
        return;
    };
    let short_only = |script: &str, ways: usize| {
        let (long, error) = (" O.define('rules')\n", " error('the long way')\n");
        let script = script.replace('\n', "\n ");
        assert_eq!(script.matches(long).count(), ways);
        redis::Script::new(&script.replace(long, error))
    };
    let arrive = short_only(scripts::ORDER_ARRIVE, 1);
    let release = short_only(scripts::ORDER_RELEASE, 1);
    let exchange = short_only(scripts::ORDER_EXCHANGE, 2);
    let mut conn = store.conn.clone();
    for algorithm in [H, W] {
        let mut keys = replica_test_key();
        keys.test_clock = format!("{}clock", keys.order_prefix);
        let _: () = conn
            .set(&keys.test_clock, 1_700_000_000_000_u64)
            .await
            .unwrap();
        let by = OrderCaller {
            gateway: "gw-a".into(),
            algorithm,
            epoch: 1,
        };
        let ttl = Duration::from_millis(TTL);
        let beat = store.slot_order_heartbeat(&keys, &by.gateway, algorithm, ttl);
        beat.await.unwrap();
        let reply = store.slot_order_reconcile(&keys, &by, &[], false).await;
        // Redis says how long it worked on it.
        let took = reply.unwrap().unwrap().script_us;
        assert!((1..1_000_000).contains(&took), "{took} us");
        let arrival = |id: u64, tenant: u128, key: u128| -> Vec<String> {
            let (tenant, key) = (Uuid::from_u128(tenant), Uuid::from_u128(key));
            let row = format!(
                "m:x 3 3 0 100 100 1 {id} 0 0 7.5 1 g{} 2 {tenant} 3 0 {key} 1 0 ",
                id % 2
            );
            row.split(' ').map(String::from).collect()
        };
        let come = |id: u64, tenant: u128, key: u128| {
            let row = arrival(id, tenant, key);
            let (arrive, conn, keys) = (&arrive, conn.clone(), &keys);
            async move { call_order(arrive, conn, keys, algorithm, &row).await }
        };
        let ending = |g: &[String]| {
            let row = [
                &g[1], &g[2], &g[3], &g[4], &g[5], &g[6], &g[7], &g[2], &g[8], &g[3],
            ];
            let mut row: Vec<String> = row.into_iter().cloned().collect();
            row.extend_from_slice(&g[9..14]);
            row.extend("s 40 9 | 1 1 0 0 1".split(' ').map(|x| x.replace('|', "")));
            row
        };
        // The pool is new, a tenant is new, a key is new, nobody is.
        let mut running = Vec::new();
        for (id, tenant, key) in [(2, 1, 1), (3, 2, 2), (4, 1, 3)] {
            let reply = come(id, tenant, key).await.unwrap();
            assert_eq!(reply[9], "1", "{reply:?}");
            running.push(reply[10..24].to_vec());
        }
        // One after the other goes, and comes back but at the end.
        for i in 0..6 {
            let row = ending(&running.remove(0));
            let reply = call_order(&release, conn.clone(), &keys, algorithm, &row).await;
            let reply = reply.unwrap_or_else(|e| panic!("{algorithm:?} {i}: {e}"));
            assert_eq!(reply[9], "0", "{reply:?}");
            if i < 3 {
                let who = [(1, 1), (2, 2), (1, 3)][i];
                let reply = come(10 + 2 * i as u64 + who.0 as u64 - 1, who.0, who.1).await;
                running.push(reply.unwrap()[10..24].to_vec());
            }
        }
        // The fourth has to wait.
        for id in [2, 4, 6] {
            let reply = come(20 + id, 1, 1).await.unwrap();
            running.push(reply[10..24].to_vec());
        }
        // Some end and as many come, in one call.
        for (i, n) in [(0, 1), (1, 2), (2, 1)] {
            let mut row = vec![n.to_string()];
            for g in running.drain(..n) {
                row.extend(ending(&g));
            }
            row.extend(["0".to_string(), "1".to_string()]);
            let mut come = arrival(30 + 4 * i, 1, 1);
            if n == 2 {
                come[6] = "2".to_string();
                come.extend_from_slice(&arrival(32 + 4 * i, 1, 1)[7..]);
            }
            row.extend(come);
            let reply = call_order(&exchange, conn.clone(), &keys, algorithm, &row).await;
            let reply = reply.unwrap_or_else(|e| panic!("{algorithm:?} {i}: {e}"));
            assert_eq!(reply[9], n.to_string(), "{reply:?}");
            for g in reply[10..10 + 14 * n].chunks(14) {
                running.push(g.to_vec());
            }
        }
        let long = come(28, 1, 1).await.unwrap_err().to_string();
        assert!(long.contains("the long way"), "{long}");
        // An error forgets the order, so it begins again.
        let beat = store.slot_order_heartbeat(&keys, &by.gateway, algorithm, ttl);
        beat.await.unwrap();
        let reply = store.slot_order_reconcile(&keys, &by, &[], false).await;
        reply.unwrap().unwrap();
        for id in [42, 44, 46] {
            let reply = come(id, 1, 1).await.unwrap();
            assert_eq!(reply[9], "1", "{reply:?}");
        }
        let mut row: Vec<String> = ["0", "0", "1"].map(String::from).to_vec();
        row.extend(arrival(50, 1, 1));
        let long = call_order(&exchange, conn.clone(), &keys, algorithm, &row).await;
        let long = long.unwrap_err().to_string();
        assert!(long.contains("the long way"), "{long}");
        let all: Vec<String> = conn.keys(format!("{}*", keys.order_prefix)).await.unwrap();
        let _: () = conn.del(all).await.unwrap();
    }
}

/// A crowd: what a call may do, and how many records are kept, is bounded,
/// and both sides stop at the same one.
#[tokio::test]
async fn the_scripts_do_what_the_model_does_with_a_crowd() {
    let Some(store) = test_store().await else {
        return;
    };
    let tenants = size("ORDER_TENANTS", 1_200) as usize;
    let (mut both, mut dice) = (Both::new(store, H).await, Dice(9));
    for gateway in ["gw-a", "GW-b"] {
        both.heartbeat(gateway).await;
        let by = both.by(gateway, 1);
        both.reconcile(&by, &[], false).await.unwrap();
    }
    let mut config = OrderConfig {
        cap: 50,
        model_cap: 50,
        global_cap: 5_000,
        global_share: 5_000,
        ..OrderConfig::default()
    };
    let mut running: [Vec<OrderGrant>; 2] = Default::default();
    let mut id = 0;
    let by = [both.by("gw-a", 1), both.by("GW-b", 1)];
    let mut waiter = |dice: &mut Dice, tenant: Uuid| {
        id += 1;
        let group = tenant.as_u128() % 5;
        OrderWaiter {
            id,
            line: 0,
            age_ms: 0,
            cost: dice.cost(),
            slots: 1,
            group: GROUPS[group as usize].into(),
            group_weight: 1 + group as i64,
            tenant,
            tenant_weight: 1 + (tenant.as_u128() % 7) as i64,
            tenant_cap: 0,
            key: uuid(dice),
            key_weight: 1,
            key_cap: 0,
            hold: None,
        }
    };
    let mut lines = [0; 2];
    for call in 0..tenants / 100 {
        both.now += 3;
        let g = call % 2;
        let waiters: Vec<OrderWaiter> = (0..100)
            .map(|_| {
                let tenant = uuid(&mut dice);
                waiter(&mut dice, tenant)
            })
            .collect();
        let reply = both.arrive(&by[g], "m:big", &config, &waiters).await;
        let reply = reply.unwrap();
        running[g].extend(reply.grants);
        lines[g] = reply.line;
    }
    let kept = both.compare().await;
    let waiting = kept.iter().filter(|line| line.starts_with("waits")).count();
    assert_eq!(waiting, tenants - 50);

    let settle = |dice: &mut Dice, grant: OrderGrant| OrderRelease {
        pool: grant.pool,
        tenant: grant.tenant,
        key: grant.key,
        slots: grant.slots,
        end: OrderEnd::Settle {
            held_ms: 1.0 + dice.roll(1 << 24) as f64 / 1.0e3,
            cost: grant.charged.cost,
        },
        charged: grant.charged,
        hold: None,
    };
    for call in 0..200 {
        both.now += 3;
        let g = call % 2;
        let Some(grant) = running[g].pop() else {
            let reply = both.poll(&by[g], &[], &[]).await.unwrap();
            running[g].extend(reply.grants);
            continue;
        };
        let reply = both.release(&by[g], &settle(&mut dice, grant)).await;
        running[g].extend(reply.unwrap().grants);
    }
    both.compare().await;

    // Room for many at once: a call gives so many, and asks for another.
    config.cap = 1_000;
    let mut more = 0;
    let mut configs = vec![("m:big".to_string(), config.clone())];
    for call in 0..400 {
        both.now += 3;
        let g = call % 2;
        let reply = both.poll(&by[g], &configs, &[]).await.unwrap();
        configs.clear();
        running[g].extend(reply.grants);
        more += usize::from(reply.more);
        if !reply.more && reply.pools.is_empty() {
            break;
        }
    }
    assert!(more > 50, "{more}");
    both.compare().await;
    // The room goes, so whoever is served leaves for good.
    config.cap = 1;
    configs.push(("m:big".to_string(), config.clone()));
    both.poll(&by[0], &configs, &[]).await.unwrap();
    let mut most = 0;
    let (mut calls, mut served) = (0, std::mem::take(&mut running));
    while let Some((g, grant)) = (0..2).find_map(|g| Some((g, served[g].pop()?))) {
        both.now += 1;
        let reply = both.release(&by[g], &settle(&mut dice, grant)).await;
        running[g].extend(reply.unwrap().grants);
        calls += 1;
        if calls % 100 == 0 {
            let kept = both.compare().await;
            let quiet = |line: &&String| line.starts_with("tenant") && line.ends_with("true");
            most = most.max(kept.iter().filter(quiet).count());
        }
    }
    assert!((400..=512).contains(&most), "{most} quiet tenants");

    // A tenant with more keys than are kept for their lead, elsewhere.
    config.cap = 1_000;
    let tenant = uuid(&mut dice);
    let mut grants = Vec::new();
    for _ in 0..7 {
        let waiters: Vec<OrderWaiter> = (0..100).map(|_| waiter(&mut dice, tenant)).collect();
        let reply = both.arrive(&by[0], "u", &config, &waiters).await.unwrap();
        grants.extend(reply.grants);
    }
    assert_eq!(grants.len(), 700);
    let last = grants.pop().unwrap();
    for grant in grants {
        let release = settle(&mut dice, grant);
        both.release(&by[0], &release).await.unwrap();
    }
    let kept = both.compare().await;
    let idle = kept
        .iter()
        .filter(|l| l.starts_with("key u ") && l.ends_with(" idle"));
    assert_eq!(idle.count(), 512);
    let release = settle(&mut dice, last);
    both.release(&by[0], &release).await.unwrap();

    // The gateways go without a word: all of it is swept away, sixteen
    // requests with every heartbeat.
    for _ in 0..tenants / 16 + 100 {
        both.now += TTL;
        both.heartbeat("a-new-one").await;
    }
    let kept = both.compare().await;
    let left = |line: &&String| {
        let kept_on_purpose = ["shared", "price", "replica", "ordering"];
        !kept_on_purpose.iter().any(|word| line.starts_with(word))
    };
    assert_eq!(kept.iter().filter(left).count(), 0);
    both.drop_keys().await;
}

/// One call of each kind that changes something, on a pool where two
/// requests run and others wait, offers are out and a slot is held.
struct Scene {
    store: RedisStore,
    keys: SlotKeys,
    config: OrderConfig,
    by: [OrderCaller; 2],
    running: OrderGrant,
}

/// The scripts that change something.
const SCRIPTS: [&str; 8] = [
    "arrive",
    "release",
    "leave",
    "poll",
    "seed",
    "reconcile",
    "heartbeat",
    "deregister",
];

impl Scene {
    async fn new(store: RedisStore) -> Self {
        let keys = replica_test_key();
        let caller = |gateway: &str| OrderCaller {
            gateway: gateway.into(),
            algorithm: H,
            epoch: 1,
        };
        let by = [caller("gw-a"), caller("GW-b")];
        for by in &by {
            let ttl = Duration::from_millis(TTL);
            store
                .slot_order_heartbeat(&keys, &by.gateway, H, ttl)
                .await
                .unwrap();
            let reply = store.slot_order_reconcile(&keys, by, &[], false).await;
            reply.unwrap().unwrap();
        }
        let config = OrderConfig {
            cap: 3,
            model_cap: 3,
            global_cap: 100,
            global_share: 100,
            floor: 0,
        };
        let mut scene = Scene {
            store,
            keys,
            config,
            by,
            running: OrderGrant {
                id: 0,
                pool: String::new(),
                tenant: Uuid::nil(),
                key: Uuid::nil(),
                slots: 0,
                charged: obleth_fairshare::Charged {
                    ledger: 0,
                    group: ("".into(), 0),
                    tenant: (Uuid::nil(), 0),
                    key: (Uuid::nil(), 0),
                    weights: [1.0; 3],
                    cost: 0.0,
                },
            },
        };
        let first = scene.arrive(0, 1..7).await.unwrap().unwrap();
        assert_eq!(first.grants.len(), 3);
        scene.running = first.grants[0].clone();
        scene.arrive(1, 7..12).await.unwrap().unwrap();
        scene
    }

    async fn arrive(&self, g: usize, ids: std::ops::Range<u64>) -> Result<OrderAnswer> {
        let waiters: Vec<OrderWaiter> = ids
            .map(|id| OrderWaiter {
                id,
                line: 0,
                age_ms: 0,
                cost: 10.0,
                slots: 1,
                group: "g".into(),
                group_weight: 1,
                tenant: Uuid::from_u128(u128::from(id % 4)),
                tenant_weight: 1,
                tenant_cap: 0,
                key: Uuid::from_u128(100 + u128::from(id)),
                key_weight: 1,
                key_cap: 0,
                hold: Some(format!("s{id}")),
            })
            .collect();
        let (keys, by) = (&self.keys, &self.by[g]);
        self.store
            .slot_order_arrive(keys, by, "m:x", &self.config, &waiters)
            .await
    }

    async fn call(&self, script: &str) -> Result<()> {
        let (store, keys, by) = (&self.store, &self.keys, &self.by[0]);
        match script {
            "arrive" => drop(self.arrive(0, 20..23).await?),
            "release" => {
                let grant = self.running.clone();
                let release = OrderRelease {
                    pool: grant.pool,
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
                drop(store.slot_order_release(keys, by, &release).await?);
            }
            "leave" => drop(store.slot_order_leave(keys, by, &[4, 5]).await?),
            "poll" => {
                let mut config = self.config.clone();
                config.cap = 6;
                let ms = Duration::from_millis(700);
                let configs = [("m:x".to_string(), config)];
                let starving = ["m:x".to_string()];
                drop(
                    store
                        .slot_order_poll(keys, by, &configs, &starving, ms, &[])
                        .await?,
                );
            }
            "reconcile" => {
                let mut by = by.clone();
                by.epoch = 2;
                drop(store.slot_order_reconcile(keys, &by, &[], false).await?);
            }
            "seed" => {
                let seed = OrderSeed {
                    groups: vec![SeedGroup {
                        name: "new".into(),
                        weight: 1,
                        lead: 1.0,
                    }],
                    ..OrderSeed::default()
                };
                let answer = store.slot_order_seed(keys, by, "m:x", &self.config, &seed);
                drop(answer.await?);
            }
            "heartbeat" => {
                let ttl = Duration::from_millis(2 * TTL);
                let live = store.slot_order_heartbeat(keys, "a-new-one", H, ttl);
                live.await?;
            }
            _ => store.slot_order_deregister(keys, "gw-a", H).await?,
        }
        Ok(())
    }

    /// Every key and what is in it.
    async fn everything(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut conn = self.store.conn.clone();
        let names: Vec<Vec<u8>> = conn
            .keys(format!("{}*", self.keys.order_prefix))
            .await
            .unwrap();
        let mut all = BTreeMap::new();
        for name in names {
            // Sorted, since a hash or set need not keep its order.
            let kind: String = redis::cmd("TYPE")
                .arg(&name)
                .query_async(&mut conn)
                .await
                .unwrap();
            let mut items: Vec<Vec<u8>> = match kind.as_str() {
                "hash" => {
                    let pairs: Vec<(Vec<u8>, Vec<u8>)> = conn.hgetall(&name).await.unwrap();
                    pairs.into_iter().map(|(a, b)| [a, b].join(&b'=')).collect()
                }
                "zset" => {
                    let pairs: Vec<(Vec<u8>, String)> =
                        conn.zrange_withscores(&name, 0, -1).await.unwrap();
                    pairs
                        .into_iter()
                        .map(|(a, b)| [a, b.into_bytes()].join(&b'='))
                        .collect()
                }
                "set" => conn.smembers(&name).await.unwrap(),
                _ => vec![conn.get(&name).await.unwrap()],
            };
            items.sort();
            all.insert(name, items.join(&b'\n'));
        }
        all
    }
}

/// A script that fails at the last moment, or that is given something that
/// makes no sense, has changed nothing.
#[tokio::test]
async fn a_script_that_fails_has_changed_nothing() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut scene = Scene::new(store.clone()).await;
    let before = scene.everything().await;
    let (keys, by) = (&scene.keys, &scene.by[0]);

    // What a gateway would never send.
    let nan = OrderConfig::default();
    let seed = OrderSeed {
        groups: vec![SeedGroup {
            name: "g".into(),
            weight: 1,
            lead: f64::NAN,
        }],
        ..OrderSeed::default()
    };
    let bad = store.slot_order_seed(keys, by, "m:x", &nan, &seed).await;
    assert!(bad.unwrap_err().to_string().contains("is not a number"));
    assert_eq!(before, scene.everything().await);

    // Refused at the first write, when all is worked out, as Redis does
    // when it is out of memory: here since the user may not.
    let url = std::env::var("OBLETH_TEST_REDIS_URL").unwrap();
    let user = format!("order-test-{}", Uuid::new_v4().simple());
    let mut conn = store.conn.clone();
    let _: () = redis::cmd("ACL")
        .arg(&[
            "SETUSER", &user, "on", ">pass", "~*", "&*", "+@all", "-hset",
        ])
        .query_async(&mut conn)
        .await
        .unwrap();
    let (scheme, host) = url.split_once("://").unwrap();
    let host = host.rsplit('@').next().unwrap();
    let refused = RedisStore::connect(&format!("{scheme}://{user}:pass@{host}")).await;
    let allowed = std::mem::replace(&mut scene.store, refused.unwrap());
    let mut answers = Vec::new();
    for name in SCRIPTS {
        answers.push((name, scene.call(name).await));
    }
    scene.store = allowed;
    let _: () = redis::cmd("ACL")
        .arg(&["DELUSER", &user])
        .query_async(&mut conn)
        .await
        .unwrap();
    for (name, answer) in answers {
        let text = answer.unwrap_err().to_string();
        assert!(text.to_lowercase().contains("acl"), "{name}: {text}");
    }
    assert_eq!(before, scene.everything().await);

    // And as they are they do change something.
    for name in SCRIPTS {
        let before = scene.everything().await;
        scene.call(name).await.unwrap();
        assert_ne!(before, scene.everything().await, "{name}");
    }
    let left = scene.everything().await;
    let _: () = conn.del(left.keys().collect::<Vec<_>>()).await.unwrap();
}

/// A gateway that has changed its algorithm reads the order that is still
/// there by the one it was made by. (Seed 50021 of 2,000 calls found that the
/// script went by the caller's.)
#[tokio::test]
async fn the_usage_of_an_order_is_read_by_its_own_algorithm() {
    let Some(store) = test_store().await else {
        return;
    };
    let mut both = Both::new(store, H).await;
    both.heartbeat("gw-a").await;
    let by = both.by("gw-a", 1);
    both.reconcile(&by, &[], false).await.unwrap();
    let config = OrderConfig {
        cap: 2,
        model_cap: 2,
        global_cap: 9,
        global_share: 9,
        ..OrderConfig::default()
    };
    let mut dice = Dice(5);
    let (capped, other) = (uuid(&mut dice), uuid(&mut dice));
    let waiter = |id: u64, tenant: Uuid, tenant_cap: usize| OrderWaiter {
        id,
        line: 0,
        age_ms: 0,
        cost: 10.0,
        slots: 1,
        group: "b".into(),
        group_weight: 1,
        tenant,
        tenant_weight: 1,
        tenant_cap,
        key: tenant,
        key_weight: 1,
        key_cap: 0,
        hold: None,
    };
    // `capped` runs one and has to wait with its second, while `other` goes on.
    let mut waiters = vec![waiter(1, capped, 1), waiter(2, capped, 1)];
    waiters.extend((3..9).map(|id| waiter(id, other, 0)));
    let mut runs = Vec::new();
    for waiter in &waiters {
        let one = std::slice::from_ref(waiter);
        let reply = both.arrive(&by, "u", &config, one).await.unwrap();
        runs.extend(reply.grants);
    }
    for _ in 0..4 {
        both.now += 5;
        let at = runs.iter().position(|r| r.tenant == other).unwrap();
        let ended = runs.remove(at);
        let release = OrderRelease {
            pool: ended.pool,
            tenant: ended.tenant,
            key: ended.key,
            slots: 1,
            end: OrderEnd::Pardon { held_ms: 5.0 },
            charged: ended.charged,
            hold: None,
        };
        runs.extend(both.release(&by, &release).await.unwrap().grants);
    }
    let everyone = [capped, other];
    for algorithm in [H, W] {
        both.algorithm = algorithm;
        both.usage("u", &everyone, &everyone).await;
    }
    let usage = both.model.usage(both.now, "u", &everyone, &everyone);
    assert!(usage.tenants[0].standing > 10.0, "it was raised: {usage:?}");
    both.drop_keys().await;
}

/// With a Redis of its own, in `OBLETH_TEST_OWN_REDIS_URL`: no memory left.
#[tokio::test]
#[ignore = "changes the memory limit of the whole Redis"]
async fn without_memory_nothing_is_changed() {
    let url = std::env::var("OBLETH_TEST_OWN_REDIS_URL").expect("OBLETH_TEST_OWN_REDIS_URL");
    let store = connect_for_tests(&url).await.unwrap();
    let scene = Scene::new(store.clone()).await;
    let before = scene.everything().await;
    let mut conn = store.conn.clone();
    let limit = |bytes: u64| {
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg("SET").arg("maxmemory").arg(bytes);
        cmd
    };
    for name in SCRIPTS {
        let _: () = limit(1).query_async(&mut conn).await.unwrap();
        let answer = scene.call(name).await;
        let _: () = limit(0).query_async(&mut conn).await.unwrap();
        let text = answer.unwrap_err().to_string();
        assert!(
            text.contains("OOM") || text.contains("maxmemory"),
            "{name}: {text}"
        );
        assert_eq!(before, scene.everything().await, "{name}");
    }
}

/// How long Redis is busy with one call, by its own clock, as p50, p99 and
/// the longest, in us: `n` tenants of five groups wait and `cap` requests
/// run; each step one ends, which serves the next, and its tenant asks again.
/// Beside it today's claim and release in a pool as large. Before that, the
/// same where nobody waits and there is room.
#[tokio::test]
#[ignore = "a measurement, about a minute; changes the slow log of the whole Redis"]
async fn measure_the_scripts() {
    let url = std::env::var("OBLETH_TEST_OWN_REDIS_URL").expect("OBLETH_TEST_OWN_REDIS_URL");
    let store = connect_for_tests(&url).await.unwrap();
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    for (name, value) in [("slowlog-log-slower-than", 0), ("slowlog-max-len", 100_000)] {
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg("SET").arg(name).arg(value);
        let _: () = cmd.query_async(&mut conn).await.unwrap();
    }
    slow_log(&mut conn).await;
    let sizes = [5, 10, 50, 100, 200, 1_000, 9_000];
    println!("tenants running cap algorithm, nobody waits: script p50 p99 max (us)");
    for size in [
        (5, 1, 64),
        (5, 20, 64),
        (200, 60, 128),
        (200, 200, 512),
        (1_000, 1_000, 2_000),
    ] {
        for algorithm in [H, W] {
            let mut times = measure_quiet(&store, &mut conn, algorithm, size).await;
            println!("{size:?} {algorithm:?}:{}", percentiles(&mut times));
        }
    }
    println!("tenants cap algorithm: script p50 p99 max (us)");
    for (algorithm, n, cap) in sizes
        .iter()
        .flat_map(|n| [(H, *n, 8), (H, *n, 64), (W, *n, 64)])
        .chain([(H, 200, 512), (H, 1_000, 2_000)])
    {
        let mut times = measure(&store, &mut conn, algorithm, n, cap).await;
        let line = format!("{n:>5} {cap:>5} {algorithm:?}:");
        println!("{line}{}", percentiles(&mut times));
    }
}

/// What each more of a kind adds to one call: three gateways, everyone waits,
/// and each calls in turn with `n` that ended and as many that came, so two of
/// three slots go to another gateway. Per call, and per request.
#[tokio::test]
#[ignore = "a measurement; changes the slow log of the whole Redis"]
async fn measure_an_exchange() {
    let url = std::env::var("OBLETH_TEST_OWN_REDIS_URL").expect("OBLETH_TEST_OWN_REDIS_URL");
    let store = connect_for_tests(&url).await.unwrap();
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    for (name, value) in [("slowlog-log-slower-than", 0), ("slowlog-max-len", 100_000)] {
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg("SET").arg(name).arg(value);
        let _: () = cmd.query_async(&mut conn).await.unwrap();
    }
    for (tenants, cap) in [(4, 64), (20, 64), (20, 256), (200, 64), (200, 256)] {
        for n in [1, 2, 4, 6, 8] {
            let mut us = exchanges(&store, &mut conn, tenants, cap, n).await;
            us.sort();
            let [p50, p99, max] = [us[us.len() / 2], us[us.len() * 99 / 100], us[us.len() - 1]];
            println!(
                "{tenants:>4} tenants, {cap:>4} slots, {n} each: {p50:>5} {p99:>5} {max:>5} us, {:>4} a request",
                p50 / n as u64
            );
        }
    }
}

async fn exchanges(
    store: &RedisStore,
    conn: &mut redis::aio::MultiplexedConnection,
    tenants: u64,
    cap: usize,
    n: usize,
) -> Vec<u64> {
    let keys = replica_test_key();
    let ttl = Duration::from_secs(600);
    let by = ["gw-a", "GW-b", "gw_B"].map(|gateway| OrderCaller {
        gateway: gateway.into(),
        algorithm: H,
        epoch: 1,
    });
    for by in &by {
        let beat = store.slot_order_heartbeat(&keys, &by.gateway, H, ttl);
        beat.await.unwrap();
        let reply = store.slot_order_reconcile(&keys, by, &[], false).await;
        reply.unwrap().unwrap();
    }
    let config = OrderConfig {
        cap,
        model_cap: cap,
        global_cap: 10_000,
        global_share: 10_000,
        floor: 0,
    };
    let (mut dice, mut id) = (Dice(tenants), 0);
    let mut waiters = |n: usize| -> Vec<OrderWaiter> {
        let mut one = || {
            id += 1;
            measured(id, u128::from(dice.roll(tenants)) + 1, &mut dice)
        };
        (0..n).map(|_| one()).collect()
    };
    let mut running: [Vec<OrderGrant>; 3] = Default::default();
    for step in 0..(3 * cap / ORDER_BATCH).max(3 * 2 * tenants as usize / ORDER_BATCH) {
        let g = step % 3;
        let some = waiters(ORDER_BATCH);
        let reply = store.slot_order_arrive(&keys, &by[g], "m:x", &config, &some);
        running[g].extend(reply.await.unwrap().unwrap().grants);
    }
    let mut us = Vec::new();
    for step in 0..600 {
        let g = step % 3;
        let mut all = OrderExchange::default();
        for _ in 0..n.min(running[g].len()) {
            let at = dice_at(step, running[g].len());
            all.ended.push(settled(running[g].swap_remove(at)));
        }
        let full = all.ended.len() == n;
        all.arrived.push(OrderArrivals {
            pool: "m:x".into(),
            config: config.clone(),
            waiters: waiters(all.ended.len()),
        });
        slow_log(conn).await;
        let reply = store.slot_order_exchange(&keys, &by[g], &all).await;
        running[g].extend(reply.unwrap().unwrap().grants);
        let took = slow_log(conn).await;
        if full {
            us.extend(took);
        }
    }
    let all: Vec<String> = conn.keys(format!("{}*", keys.order_prefix)).await.unwrap();
    let _: () = conn.del(all).await.unwrap();
    us
}

/// What one look at a pool costs Redis, with as many tenants and as many keys
/// as one call asks for (a gateway asks for 100 of both together at most), all waiting.
#[tokio::test]
#[ignore = "a measurement, some seconds; changes the slow log of the whole Redis"]
async fn measure_a_look() {
    let url = std::env::var("OBLETH_TEST_OWN_REDIS_URL").expect("OBLETH_TEST_OWN_REDIS_URL");
    let store = connect_for_tests(&url).await.unwrap();
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    for (name, value) in [("slowlog-log-slower-than", 0), ("slowlog-max-len", 100_000)] {
        let mut cmd = redis::cmd("CONFIG");
        cmd.arg("SET").arg(name).arg(value);
        let _: () = cmd.query_async(&mut conn).await.unwrap();
    }
    let config = OrderConfig {
        cap: 8,
        model_cap: 8,
        global_cap: 64,
        global_share: 64,
        floor: 0,
    };
    for n in [5, 50, 200] {
        let keys = replica_test_key();
        let by = OrderCaller {
            gateway: "a".into(),
            algorithm: H,
            epoch: 1,
        };
        let ttl = Duration::from_secs(600);
        let beat = store.slot_order_heartbeat(&keys, &by.gateway, H, ttl);
        beat.await.unwrap();
        let reply = store.slot_order_reconcile(&keys, &by, &[], false).await;
        reply.unwrap().unwrap();
        let mut dice = Dice(n);
        let all: Vec<_> = (0..n)
            .map(|t| measured(t + 1, u128::from(t) + 1, &mut dice))
            .collect();
        for some in all.chunks(ORDER_BATCH) {
            let reply = store.slot_order_arrive(&keys, &by, "m:x", &config, some);
            reply.await.unwrap().unwrap();
        }
        let tenants: Vec<_> = all.iter().map(|w| w.tenant).collect();
        let of_keys: Vec<_> = all.iter().map(|w| w.key).collect();
        slow_log(&mut conn).await;
        for _ in 0..100 {
            let found = store.slot_order_usage(&keys, H, "m:x", &tenants, &of_keys);
            assert_eq!(found.await.unwrap().tenants.len(), tenants.len());
        }
        let mut times = [("look", slow_log(&mut conn).await)];
        println!("{n} tenants and keys:{}", percentiles(&mut times));
        let left: Vec<String> = conn.keys(format!("{}*", keys.order_prefix)).await.unwrap();
        let _: () = conn.del(left).await.unwrap();
    }
}

fn dice_at(step: usize, len: usize) -> usize {
    step * 7 % len
}

fn percentiles(times: &mut [(&'static str, Vec<u64>)]) -> String {
    let mut line = String::new();
    for (name, us) in times.iter_mut().filter(|(_, us)| !us.is_empty()) {
        us.sort();
        let at = |part: usize| us[(us.len() * part / 100).min(us.len() - 1)];
        line += &format!("  {name} {} {} {}", at(50), at(99), us[us.len() - 1]);
    }
    line
}

/// The exec times of the EVALSHA calls since the last reset, in their order.
/// Not asked for between two calls: Redis would forget what it has at hand.
async fn slow_log(conn: &mut redis::aio::MultiplexedConnection) -> Vec<u64> {
    type Entry = (u64, u64, u64, Vec<redis::Value>, String, String);
    let mut cmd = redis::cmd("SLOWLOG");
    let all: Vec<Entry> = cmd.arg("GET").arg(-1).query_async(conn).await.unwrap();
    let script = |e: &Entry| e.3[0] == redis::Value::BulkString(b"EVALSHA".to_vec());
    let times = all.iter().rev().filter(|e| script(e));
    let times = times.map(|e| e.2).collect();
    let mut cmd = redis::cmd("SLOWLOG");
    let _: () = cmd.arg("RESET").query_async(conn).await.unwrap();
    times
}

fn measured(id: u64, tenant: u128, dice: &mut Dice) -> OrderWaiter {
    OrderWaiter {
        id,
        line: 0,
        age_ms: 0,
        cost: 100.0 + dice.roll(900) as f64 / 7.0,
        slots: 1,
        group: GROUPS[(tenant % 5) as usize].into(),
        group_weight: 100 + (tenant % 5) as i64,
        tenant: Uuid::from_u128(tenant),
        tenant_weight: 100,
        tenant_cap: 0,
        key: Uuid::from_u128(tenant << 64),
        key_weight: 100,
        key_cap: 0,
        hold: None,
    }
}

/// Nobody waits: of `n` tenants `busy` requests run, there is room for `cap`,
/// and each step one ends and another comes.
async fn measure_quiet(
    store: &RedisStore,
    conn: &mut redis::aio::MultiplexedConnection,
    algorithm: FairshareAlgorithm,
    (n, busy, cap): (u64, u64, usize),
) -> Vec<(&'static str, Vec<u64>)> {
    let keys = replica_test_key();
    let by = OrderCaller {
        gateway: "gw-a".into(),
        algorithm,
        epoch: 1,
    };
    let ttl = Duration::from_secs(600);
    let beat = store.slot_order_heartbeat(&keys, &by.gateway, algorithm, ttl);
    beat.await.unwrap();
    let reply = store.slot_order_reconcile(&keys, &by, &[], false).await;
    reply.unwrap().unwrap();
    let config = OrderConfig {
        cap,
        model_cap: cap,
        global_cap: 10_000,
        global_share: 10_000,
        floor: 0,
    };
    let (mut dice, mut running) = (Dice(n), Vec::new());
    for step in 0..busy + 600 {
        if step == busy {
            slow_log(conn).await;
        }
        if step >= busy {
            let grant: OrderGrant = running.swap_remove(step as usize * 7 % running.len());
            let release = settled(grant);
            let reply = store.slot_order_release(&keys, &by, &release).await;
            reply.unwrap().unwrap();
        }
        let tenant = if step < busy { step % n } else { dice.roll(n) };
        let waiters = [measured(step + 1, u128::from(tenant) + 1, &mut dice)];
        let reply = store.slot_order_arrive(&keys, &by, "m:x", &config, &waiters);
        let grants = reply.await.unwrap().unwrap().grants;
        assert_eq!(grants.len(), 1);
        running.extend(grants);
    }
    let both = slow_log(conn).await;
    let releases = both.iter().step_by(2).copied().collect();
    let arrivals = both.iter().skip(1).step_by(2).copied().collect();
    let all: Vec<String> = conn.keys(format!("{}*", keys.order_prefix)).await.unwrap();
    for some in all.chunks(1_000) {
        let _: () = conn.del(some).await.unwrap();
    }
    slow_log(conn).await;
    vec![("release", releases), ("arrive", arrivals)]
}

/// The end of a request that took a tenth longer than was thought.
fn settled(grant: OrderGrant) -> OrderRelease {
    OrderRelease {
        pool: grant.pool,
        tenant: grant.tenant,
        key: grant.key,
        slots: 1,
        end: OrderEnd::Settle {
            held_ms: grant.charged.cost * 1.1,
            cost: grant.charged.cost,
        },
        charged: grant.charged,
        hold: None,
    }
}

async fn measure(
    store: &RedisStore,
    conn: &mut redis::aio::MultiplexedConnection,
    algorithm: FairshareAlgorithm,
    n: usize,
    cap: usize,
) -> Vec<(&'static str, Vec<u64>)> {
    use obleth_fairshare::{SlotClaim, SlotRelease};
    let keys = replica_test_key();
    let ttl = Duration::from_secs(600);
    let by = ["gw-a", "GW-b"].map(|gateway| OrderCaller {
        gateway: gateway.into(),
        algorithm,
        epoch: 1,
    });
    for by in &by {
        let beat = store.slot_order_heartbeat(&keys, &by.gateway, algorithm, ttl);
        beat.await.unwrap();
        let reply = store.slot_order_reconcile(&keys, by, &[], false).await;
        reply.unwrap().unwrap();
    }
    let config = OrderConfig {
        cap,
        model_cap: cap,
        global_cap: 10_000,
        global_share: 10_000,
        floor: 0,
    };
    let mut dice = Dice(n as u64);
    let mut id = 0;
    let mut waiter = |tenant: u128| {
        id += 1;
        measured(id, tenant, &mut dice)
    };
    // Everyone has two in line beside those that run.
    let mut running = Vec::new();
    let all: Vec<u128> = (0..2 * n + cap).map(|i| (i % n) as u128 + 1).collect();
    for some in all.chunks(ORDER_BATCH) {
        let waiters: Vec<OrderWaiter> = some.iter().map(|t| waiter(*t)).collect();
        let reply = store.slot_order_arrive(&keys, &by[0], "m:x", &config, &waiters);
        running.extend(reply.await.unwrap().unwrap().grants);
    }
    let batches = slow_log(conn).await;
    let steps = if n >= 1_000 { 1_000 } else { 500 };
    for step in 0..steps {
        let grant = running.swap_remove(step * 7 % running.len());
        let tenant = grant.tenant.as_u128();
        let release = settled(grant);
        let reply = store.slot_order_release(&keys, &by[0], &release).await;
        let reply = reply.unwrap().unwrap();
        assert_eq!(reply.grants.len(), 1);
        running.extend(reply.grants);
        let again = [waiter(tenant)];
        let reply = store.slot_order_arrive(&keys, &by[0], "m:x", &config, &again);
        reply.await.unwrap().unwrap();
    }
    let both = slow_log(conn).await;
    let releases = both.iter().step_by(2).copied().collect();
    let arrivals = both.iter().skip(1).step_by(2).copied().collect();
    for _ in 0..100 {
        store
            .slot_order_poll(&keys, &by[1], &[], &[], ttl, &[])
            .await
            .unwrap()
            .unwrap();
    }
    let polls = slow_log(conn).await;
    for _ in 0..20 {
        let beat = store.slot_order_heartbeat(&keys, "GW-b", algorithm, ttl);
        beat.await.unwrap();
    }
    let beats = slow_log(conn).await;
    // The most one call gives.
    let mut raised = config;
    for _ in 0..if n < 50 { 0 } else { 5 } {
        raised.cap += 8;
        let changed = [("m:x".to_string(), raised.clone())];
        let reply = store.slot_order_poll(&keys, &by[0], &changed, &[], ttl, &[]);
        let reply = reply.await.unwrap().unwrap();
        assert_eq!(reply.grants.len(), 8);
        running.extend(reply.grants);
    }
    let eight = slow_log(conn).await;

    // What is rare: many held slots run out at once, a gateway with a long
    // line starts over, and so does the one that runs everything.
    let mut pipe = redis::pipe();
    for i in 0..64 {
        let tenant = Uuid::from_u128((i % n) as u128 + 1);
        let key = Uuid::from_u128(((i % n) as u128 + 1) << 64);
        let fields = [
            "g".to_string(),
            "p|m:x".into(),
            format!("t|m:x|{tenant}"),
            format!("k|m:x|{key}"),
        ];
        let id = format!("held-{i}");
        for field in &fields {
            pipe.hincr(&keys.totals, field, 1);
            pipe.hset(format!("{}{id}", keys.hold_prefix), field, 1);
        }
        pipe.zadd(&keys.holds, id, 1);
    }
    let _: () = pipe.query_async(conn).await.unwrap();
    let ran_out = store.slot_order_poll(&keys, &by[1], &[], &[], ttl, &[]);
    ran_out.await.unwrap().unwrap();
    let ran_out = slow_log(conn).await;
    let many: Vec<OrderWaiter> = (0..64).map(|i| waiter((i % n) as u128 + 1)).collect();
    let reply = store.slot_order_arrive(&keys, &by[1], "m:x", &raised, &many);
    reply.await.unwrap().unwrap();
    slow_log(conn).await;
    let again = OrderCaller {
        epoch: 2,
        ..by[1].clone()
    };
    let reply = store.slot_order_reconcile(&keys, &again, &[], false).await;
    reply.unwrap().unwrap();
    let line_lost = slow_log(conn).await;
    let mut held: BTreeMap<u128, usize> = BTreeMap::new();
    for grant in &running {
        *held.entry(grant.tenant.as_u128()).or_default() += 1;
    }
    let holdings = PoolHoldings {
        pool: "m:x".into(),
        in_flight: running.len(),
        slots: running.len(),
        tenants: held
            .iter()
            .map(|(t, n)| (Uuid::from_u128(*t), *n))
            .collect(),
        keys: held
            .iter()
            .map(|(t, n)| (Uuid::from_u128(*t << 64), *n))
            .collect(),
    };
    let again = OrderCaller {
        epoch: 2,
        ..by[0].clone()
    };
    let reply = store
        .slot_order_reconcile(&keys, &again, &[holdings], false)
        .await;
    reply.unwrap().unwrap();
    let reconcile = slow_log(conn).await;

    // Today's path: a claim, refused or granted, and a release.
    let claim = |tenant: u128| SlotClaim {
        pool: "m:y".into(),
        tenant: Uuid::from_u128(tenant),
        key: Uuid::from_u128(tenant << 64),
        pool_cap: cap,
        global_cap: 10_000,
        slots: 1,
        sibling: None,
        background: false,
        tenant_cap: None,
        key_cap: None,
        hold: None,
        redeem_only: false,
        starving: false,
        floor: 0,
        model_cap: cap,
    };
    for t in 0..cap {
        let claim = claim((t % n) as u128 + 1);
        store.slot_acquire(&keys, "gw-a", &claim).await.unwrap();
    }
    slow_log(conn).await;
    for step in 0..500 {
        let tenant = (step % n.min(cap)) as u128 + 1;
        let slot = SlotRelease {
            pool: "m:y".into(),
            tenant: Uuid::from_u128(tenant),
            key: Uuid::from_u128(tenant << 64),
            slots: 1,
            sibling: None,
        };
        // Refused, and once it is free granted.
        let refused = store.slot_acquire(&keys, "gw-a", &claim(tenant)).await;
        refused.unwrap();
        store.slot_release(&keys, "gw-a", &slot).await.unwrap();
        let granted = store.slot_acquire(&keys, "gw-a", &claim(tenant)).await;
        granted.unwrap();
    }
    let three = slow_log(conn).await;
    let frees = three.iter().skip(1).step_by(3).copied().collect();
    let claims = three
        .iter()
        .step_by(3)
        .chain(three.iter().skip(2).step_by(3));
    let claims = claims.copied().collect();
    let all: Vec<String> = conn.keys(format!("{}*", keys.order_prefix)).await.unwrap();
    let _: () = conn.del(all).await.unwrap();
    slow_log(conn).await;
    vec![
        ("release", releases),
        ("8 slots", eight),
        ("arrive", arrivals),
        ("a batch", batches),
        ("poll", polls),
        ("heartbeat", beats),
        ("many ran out", ran_out),
        ("line lost", line_lost),
        ("reconcile", reconcile),
        ("today: claim", claims),
        ("release", frees),
    ]
}
