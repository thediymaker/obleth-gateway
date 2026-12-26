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
                self.both.poll(&by, &[], &[pool]).await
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
