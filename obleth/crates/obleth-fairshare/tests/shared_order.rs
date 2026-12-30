//! Who gets how much of a model, on one gateway and on three (#110, #111,
//! #112). Callers hold their slots for 20 ms of real time and send the next
//! request at once; a share is a share of the slot time handed out.
//!
//! The one-gateway shares are asserted, and so is that three gateways with
//! one order (`together_*`) are within 2 points of them. What three gateways
//! give that decide each for itself is recorded below, and printed by the
//! ignored tests:
//!
//! ```text
//! cargo test -p obleth-fairshare --test shared_order -- --ignored --nocapture --test-threads=4
//! ```
//!
//! Recorded before the order was shared, in 6 s windows, share of A / B and
//! slot time used:
//!
//! ```text
//!                                              one gateway      three gateways
//! a  A 60 on one gateway, B 60 on all three    50/50  97%       15/85  92%
//! b  A 60 on one, B 12 on another              50/50  97%       50/50  92%
//! c  as a, weights 3:1                         75/25  97%       37/63  92%
//! d  A 120 on one, B 1 on another              92/8   97%       92/8   92%
//! e  A 120 on all three, B 1 on one            92/8   97%       95/5   89%
//! f  A 120 on two, B 12 on the third           50/50  97%       72/28  90%
//! g  A bills 20 times too much up front        50/50  97%       50/50  86%
//! h  A 120, B 1 that bills 20 times too much   92/8   97%       92/8   88%
//! i  A 120, B 1                                92/8   97%       92/8   88%
//! ```
//!
//! With one order, all in memory, share of A on one gateway, on three that
//! decide each for itself and on three with one order: a 50, 17, 50; b 50,
//! 51, 50; c 75, 34, 75; d 92, 92, 92; e 93, 94, 92; f 50, 67, 50; g 50, 50,
//! 50; h 92, 92, 93; i 92, 93, 93.
//!
//! Five equal groups on a pool of two, the fifth joining after 2 or 10 s
//! (an even share is 20%): while groups had no clock and a cap applied with
//! fewer slots than groups, it had 26 to 29% when new and 6 to 21% after a
//! burst of its own, waiting up to 1.9 s for its first slot. Now it has 20%
//! either way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::{
    AdmitRequest, FairShare, InMemoryCluster, SharedSlotsConfig, SlotMode, StaticCapacity,
};
use uuid::Uuid;

mod common;

/// `loops` callers of one tenant on one gateway, each sending its next
/// request when the last one ends.
#[derive(Clone)]
struct Callers {
    gateway: usize,
    tenant: Uuid,
    group: &'static str,
    group_weight: i64,
    weight: i64,
    cost: u32,
    loops: usize,
}

fn callers(gateway: usize, tenant: Uuid, loops: usize) -> Callers {
    Callers {
        gateway,
        tenant,
        group: "g",
        group_weight: 1,
        weight: 1,
        cost: 1000,
        loops,
    }
}

const HOLD: Duration = Duration::from_millis(20);

/// Who decides who goes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deciding {
    /// The only gateway.
    One,
    /// Each of three, among its own requests.
    Each,
    /// One order for the three of them.
    Together,
}

async fn fleet(who: Deciding) -> Vec<FairShare> {
    let n = if who == Deciding::One { 1 } else { 3 };
    let config = SharedSlotsConfig {
        shared_order: who == Deciding::Together,
        ..SharedSlotsConfig::default()
    };
    let algorithm = FairshareAlgorithm::Hierarchical;
    if who == Deciding::One {
        let alone = FairShare::start(Arc::new(StaticCapacity::new(4096)), algorithm, 32);
        return vec![alone];
    }
    let fleet = common::fleet(&InMemoryCluster::new(), n, 4096, algorithm, &config);
    for fs in &fleet {
        let stats = fs.stats();
        while stats.mode() != SlotMode::Shared
            || stats.order.on.load(Ordering::Relaxed) != config.shared_order
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    fleet
}

#[derive(Default)]
struct Got {
    slot_ms: Mutex<f64>,
    waits: Mutex<Vec<f64>>,
}

impl Got {
    fn slot_ms(&self) -> f64 {
        *self.slot_ms.lock().unwrap()
    }

    fn mean_wait(&self) -> f64 {
        let waits = self.waits.lock().unwrap();
        waits.iter().sum::<f64>() / waits.len().max(1) as f64
    }
}

fn ms(from: Instant) -> f64 {
    from.elapsed().as_secs_f64() * 1000.0
}

fn start(fleet: &[FairShare], callers: &Callers, cap: usize, stop: &Arc<AtomicBool>) -> Arc<Got> {
    let got = Arc::new(Got::default());
    for _ in 0..callers.loops {
        let fs = fleet[callers.gateway % fleet.len()].clone();
        let (callers, stop, got) = (callers.clone(), stop.clone(), got.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let asked = Instant::now();
                let request = AdmitRequest::new(callers.tenant, "m", callers.cost)
                    .model_cap(cap)
                    .weight(callers.weight)
                    .key(callers.tenant, 1)
                    .group(callers.group, callers.group_weight);
                let Some(admitted) = fs.admit(request).await else {
                    return;
                };
                got.waits.lock().unwrap().push(ms(asked));
                let began = Instant::now();
                tokio::time::sleep(HOLD).await;
                *got.slot_ms.lock().unwrap() += ms(began);
                drop(admitted);
            }
        });
    }
    got
}

const CAP: usize = 12;

struct Scenario {
    name: &'static str,
    /// A's share, in percent, were every gateway to serve one line.
    fair: f64,
    callers: fn(Uuid, Uuid) -> Vec<Callers>,
}

const SPREAD: Scenario = Scenario {
    name: "a  A 60 on one gateway, B 60 on all three",
    fair: 50.0,
    callers: |a, b| {
        vec![
            callers(0, a, 60),
            callers(0, b, 20),
            callers(1, b, 20),
            callers(2, b, 20),
        ]
    },
};
const APART: Scenario = Scenario {
    name: "b  A 60 on one, B 12 on another",
    fair: 50.0,
    callers: |a, b| vec![callers(0, a, 60), callers(1, b, 12)],
};
const WEIGHTS: Scenario = Scenario {
    name: "c  weights 3:1, A on one gateway, B on the others",
    fair: 75.0,
    callers: |a, b| {
        vec![
            Callers {
                weight: 3,
                ..callers(0, a, 60)
            },
            callers(1, b, 30),
            callers(2, b, 30),
        ]
    },
};
const LIGHT_APART: Scenario = Scenario {
    name: "d  A 120 on one, B 1 on another",
    fair: 92.0,
    callers: |a, b| vec![callers(0, a, 120), callers(1, b, 1)],
};
const LIGHT_BESIDE: Scenario = Scenario {
    name: "e  A 120 on all three, B 1 on one",
    fair: 92.0,
    callers: |a, b| {
        vec![
            callers(0, a, 40),
            callers(1, a, 40),
            callers(2, a, 40),
            callers(1, b, 1),
        ]
    },
};
const TWO_TO_ONE: Scenario = Scenario {
    name: "f  A 120 on two, B 12 on the third",
    fair: 50.0,
    callers: |a, b| vec![callers(0, a, 60), callers(1, a, 60), callers(2, b, 12)],
};
const OVERBILLED: Scenario = Scenario {
    name: "g  A bills 20 times too much up front",
    fair: 50.0,
    callers: |a, b| {
        vec![
            Callers {
                cost: 20_000,
                ..callers(0, a, 60)
            },
            callers(0, b, 60),
        ]
    },
};
const OVERBILLED_LIGHT: Scenario = Scenario {
    name: "h  A 120, B 1 that bills 20 times too much",
    fair: 92.0,
    callers: |a, b| {
        vec![
            callers(0, a, 120),
            Callers {
                cost: 20_000,
                ..callers(0, b, 1)
            },
        ]
    },
};
const LIGHT: Scenario = Scenario {
    name: "i  A 120, B 1",
    fair: 92.0,
    callers: |a, b| vec![callers(0, a, 120), callers(0, b, 1)],
};

/// Before a share is measured. The first slots go to whoever is there first,
/// whatever the weights: over 3 s that takes up to a point off a share.
const WARM_UP: Duration = Duration::from_millis(500);

/// Run `scenario` for `secs`: A's share in percent, and the part of the
/// pool's slot time that was used.
async fn share_of_a(scenario: &Scenario, who: Deciding, secs: u64) -> (f64, f64) {
    let fleet = fleet(who).await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let stop = Arc::new(AtomicBool::new(false));
    let got: Vec<(Uuid, Arc<Got>)> = (scenario.callers)(a, b)
        .iter()
        .map(|c| (c.tenant, start(&fleet, c, CAP, &stop)))
        .collect();
    tokio::time::sleep(WARM_UP).await;
    let before: Vec<f64> = got.iter().map(|(_, g)| g.slot_ms()).collect();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let after: Vec<f64> = got.iter().map(|(_, g)| g.slot_ms()).collect();
    stop.store(true, Ordering::Relaxed);
    let sum = |tenant: Uuid| -> f64 {
        let spans = got.iter().zip(before.iter().zip(&after));
        spans
            .filter(|((t, _), _)| *t == tenant)
            .map(|(_, (before, after))| after - before)
            .sum()
    };
    let total = sum(a) + sum(b);
    let wait = |tenant: Uuid| {
        let of = got.iter().filter(|(t, _)| *t == tenant);
        let waits: Vec<f64> = of
            .flat_map(|(_, g)| g.waits.lock().unwrap().clone())
            .collect();
        waits.iter().sum::<f64>() / waits.len().max(1) as f64
    };
    let share = 100.0 * sum(a) / total;
    let used = 100.0 * total / (secs as f64 * 1000.0 * CAP as f64);
    println!(
        "{} | {who:?} | A {share:.0}% B {:.0}% | used {used:.0}% | waits A {:.0} ms, B {:.0} ms",
        scenario.name,
        100.0 - share,
        wait(a),
        wait(b),
    );
    (share, used)
}

/// One gateway serves one line: each tenant has its share by weight, or
/// all it asks for when that is less, and next to no slot stands empty.
macro_rules! one_gateway_shares {
    ($($test:ident: $scenario:expr,)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $test() {
            let (share, used) = share_of_a(&$scenario, Deciding::One, 2).await;
            assert!(
                (share - $scenario.fair).abs() <= 4.0,
                "A had {share:.1}%, fair is {}%",
                $scenario.fair
            );
            assert!(used >= 60.0, "only {used:.0}% of the slot time was used");
        }
    )*};
}

one_gateway_shares! {
    equal_tenants_share_evenly: SPREAD,
    a_tenant_with_fewer_callers_shares_evenly: APART,
    tenants_share_by_weight: WEIGHTS,
    a_light_tenant_has_all_it_asks_for: LIGHT_APART,
    a_light_tenant_has_all_it_asks_for_beside_many_callers: LIGHT_BESIDE,
    ten_times_the_callers_get_no_more: TWO_TO_ONE,
    a_high_estimate_costs_no_share: OVERBILLED,
    a_high_estimate_costs_a_light_tenant_no_share: OVERBILLED_LIGHT,
    a_light_tenant_beside_a_heavy_one: LIGHT,
}

/// Three gateways that share one order give everybody what one gateway does.
macro_rules! together_as_one {
    ($($test:ident: $scenario:expr,)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $test() {
            let (one, _) = share_of_a(&$scenario, Deciding::One, 2).await;
            let (share, used) = share_of_a(&$scenario, Deciding::Together, 3).await;
            assert!(
                (share - one).abs() <= 2.0,
                "A had {share:.1}%, with one gateway {one:.1}%"
            );
            assert!(used >= 60.0, "only {used:.0}% of the slot time was used");
        }
    )*};
}

together_as_one! {
    together_equal_tenants_share_evenly: SPREAD,
    together_a_tenant_with_fewer_callers_shares_evenly: APART,
    together_tenants_share_by_weight: WEIGHTS,
    together_a_light_tenant_has_all_it_asks_for: LIGHT_APART,
    together_a_light_tenant_has_all_it_asks_for_beside_many_callers: LIGHT_BESIDE,
    together_ten_times_the_callers_get_no_more: TWO_TO_ONE,
    together_a_high_estimate_costs_no_share: OVERBILLED,
    together_a_high_estimate_costs_a_light_tenant_no_share: OVERBILLED_LIGHT,
    together_a_light_tenant_beside_a_heavy_one: LIGHT,
}

/// Prints the table at the top of this file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, about two minutes"]
async fn measure_shares() {
    for scenario in [
        SPREAD,
        APART,
        WEIGHTS,
        LIGHT_APART,
        LIGHT_BESIDE,
        TWO_TO_ONE,
        OVERBILLED,
        OVERBILLED_LIGHT,
        LIGHT,
    ] {
        for who in [Deciding::One, Deciding::Each, Deciding::Together] {
            share_of_a(&scenario, who, 6).await;
        }
    }
}

const BUSY: [&str; 4] = ["y1", "y2", "y3", "y4"];

/// Four groups busy all along on a pool of two, and a fifth that joins them
/// after `lead`, having filled the pool alone until then (`burst`) or not
/// been there at all. Its share of the slot time in each of `windows`, in
/// percent: even is 20.
async fn late_group(lead: Duration, burst: bool, windows: &[Duration]) -> Vec<f64> {
    const POOL: usize = 2;
    let fleet = fleet(Deciding::One).await;
    let of = |tenant: Uuid, group: &'static str, loops: usize| Callers {
        group,
        ..callers(0, tenant, loops)
    };
    let late = Uuid::new_v4();
    let busy: Vec<(Uuid, &str)> = BUSY.iter().map(|g| (Uuid::new_v4(), *g)).collect();
    let (before, after) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    for (tenant, group) in &busy {
        let loops = if burst { 1 } else { 10 };
        start(&fleet, &of(*tenant, group, loops), POOL, &before);
    }
    if burst {
        start(&fleet, &of(late, "late", 8), POOL, &before);
    }
    tokio::time::sleep(lead).await;
    before.store(true, Ordering::Relaxed);
    let others: Vec<Arc<Got>> = busy
        .iter()
        .map(|(tenant, group)| start(&fleet, &of(*tenant, group, 10), POOL, &after))
        .collect();
    // What the lead-up left in the queue is served first.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mine = start(&fleet, &of(late, "late", 10), POOL, &after);
    let mut shares = Vec::new();
    for window in windows {
        let total = || others.iter().map(|g| g.slot_ms()).sum::<f64>();
        let (theirs_before, mine_before) = (total(), mine.slot_ms());
        tokio::time::sleep(*window).await;
        let (theirs, own) = (total() - theirs_before, mine.slot_ms() - mine_before);
        shares.push(100.0 * own / (own + theirs));
    }
    after.store(true, Ordering::Relaxed);
    println!(
        "late group after {} s, {} | {} | waits {:.0} ms",
        lead.as_secs(),
        if burst { "had a burst" } else { "new" },
        shares
            .iter()
            .map(|s| format!("{s:.0}%"))
            .collect::<Vec<_>>()
            .join(" "),
        mine.mean_wait()
    );
    shares
}

/// A fifth of the pool from its first second on, whether the group is new or
/// had the pool to itself before the others came.
async fn a_late_group_gets_its_part(burst: bool) {
    let windows = [Duration::from_secs(1), Duration::from_secs(2)];
    let shares = late_group(Duration::from_secs(1), burst, &windows).await;
    for share in shares {
        assert!((18.0..=22.0).contains(&share), "{share:.1}% instead of 20%");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_group_gets_its_part() {
    a_late_group_gets_its_part(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_gets_its_part_after_a_burst() {
    a_late_group_gets_its_part(true).await;
}

/// Two that weigh 5:4 on a pool of three, groups or tenants of one, and after
/// a second and a half two more that weigh 4 each. Each one's share of the
/// slot time while there are two, and in the second after the others came.
async fn odd_slots(as_groups: bool) -> (Vec<f64>, Vec<f64>) {
    const POOL: usize = 3;
    let fleet = fleet(Deciding::One).await;
    let stop = Arc::new(AtomicBool::new(false));
    let begin = |group: &'static str, weight: i64| {
        let mut callers = callers(0, Uuid::new_v4(), 10);
        if as_groups {
            (callers.group, callers.group_weight) = (group, weight);
        } else {
            callers.weight = weight;
        }
        start(&fleet, &callers, POOL, &stop)
    };
    let shares = |got: &[f64]| -> Vec<f64> {
        let all: f64 = got.iter().sum();
        got.iter().map(|got| 100.0 * got / all).collect()
    };
    let mut got = vec![begin("a", 5), begin("b", 4)];
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let first: Vec<f64> = got.iter().map(|g| g.slot_ms()).collect();
    got.extend([begin("c", 4), begin("d", 4)]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let then: Vec<f64> = (0..4)
        .map(|i| got[i].slot_ms() - first.get(i).unwrap_or(&0.0))
        .collect();
    stop.store(true, Ordering::Relaxed);
    let (first, then) = (shares(&first), shares(&then));
    println!("5:4 on three slots {first:.0?}, then with two more {then:.0?}");
    (first, then)
}

/// The odd slot goes around by weight, and nobody has to pay for it later.
/// With the odd slot always the first one's it was 67 to 33 before, and the
/// first one had nothing at all for most of the second after.
async fn an_odd_slot_leaves_no_debt(as_groups: bool) {
    let (first, then) = odd_slots(as_groups).await;
    let near = |had: f64, fair: f64| assert!((had - fair).abs() <= 5.0, "{had:.1}% of {fair}%");
    near(first[0], 55.6);
    near(first[1], 44.4);
    near(then[0], 29.4);
    then[1..].iter().for_each(|had| near(*had, 23.5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_odd_slot_leaves_a_group_no_debt() {
    an_odd_slot_leaves_no_debt(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_odd_slot_leaves_a_tenant_no_debt() {
    an_odd_slot_leaves_no_debt(false).await;
}

/// Prints the late group's shares in three windows of 2 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, about a minute"]
async fn measure_late_groups() {
    for burst in [false, true] {
        for lead in [2, 10] {
            let windows = [Duration::from_secs(2); 3];
            late_group(Duration::from_secs(lead), burst, &windows).await;
        }
    }
}
