use super::*;

mod naive;

/// What the tests read and set of an order.
impl PoolOrder {
    /// A bill of `cost` to where `tenant` and `key` stand now.
    pub(crate) fn charged_now(&self, tenant: Uuid, key: Uuid, cost: f64) -> Charged {
        let t = self.tenant(&tenant);
        let k = self.keys.get(&key);
        let name = t.map_or_else(|| GroupId::from(""), |t| t.group.clone());
        let g = self.groups.get(&name);
        Charged {
            ledger: self.ledger,
            group: (name, g.map_or(0, |g| g.seq)),
            tenant: (tenant, t.map_or(0, |t| t.seq)),
            key: (key, k.map_or(0, |k| k.seq)),
            weights: [
                g.map_or(1, |g| g.weight) as f64,
                t.map_or(1, |t| t.weight) as f64,
                k.map_or(1, |k| k.weight) as f64,
            ],
            cost,
        }
    }

    /// The clock of `group`'s tenants under the hierarchical algorithm.
    pub(crate) fn tenant_clock(&self, group: &str) -> f64 {
        self.groups[group].scope.clock
    }

    pub(crate) fn set_tenant_clock(&mut self, group: &str, clock: f64) {
        let group = self.meta_group(group, 100);
        self.group_mut(&group).scope.clock = clock;
    }

    pub(crate) fn is_held(&mut self, tenant: &Uuid) -> bool {
        self.scan();
        self.tenants[tenant].held.is_some()
    }

    pub(crate) fn is_quiet(&self, tenant: &Uuid) -> bool {
        self.tenant(tenant).is_none_or(Tenant::is_quiet)
    }

    pub(crate) fn forget(&mut self, tenant: &Uuid) {
        self.drop_tenant(*tenant);
    }
}

// ---- against a naive version ------------------------------------------------

fn say_group(name: &str, seq: u64, v: f64, clock: f64, n: (usize, usize)) -> String {
    let (v, clock) = (v.to_bits(), clock.to_bits());
    format!("group {name}#{seq} at {v:x} clock {clock:x} {n:?}")
}

fn say_tenant(id: Uuid, seq: u64, group: &str, v: f64, clock: f64, n: (usize, usize)) -> String {
    let (v, clock) = (v.to_bits(), clock.to_bits());
    format!("tenant {id}#{seq} in {group} at {v:x} clock {clock:x} {n:?}")
}

fn say_key(id: Uuid, seq: u64, tenant: Uuid, v: f64, n: (usize, usize)) -> String {
    format!("key {id}#{seq} of {tenant} at {:x} {n:?}", v.to_bits())
}

impl PoolOrder {
    /// Everything it knows, with the raises it has put off made.
    fn state(&self) -> Vec<String> {
        let shown = |v: f64, held: Option<f64>, clock: f64| {
            let (mut v, mut held) = (v, held);
            catch_up(&mut v, &mut held, clock);
            v
        };
        let mut state = vec![format!("group clock {:x}", self.group_clock.to_bits())];
        if self.algorithm == FairshareAlgorithm::Weighted {
            state.push(format!("clock {:x}", self.all.clock.to_bits()));
        }
        state.extend(self.groups.iter().map(|(name, g)| {
            let v = shown(g.v, g.held, self.group_clock);
            let n = (g.waiting, g.running);
            say_group(name, g.seq, v, g.scope.clock, n)
        }));
        state.extend(self.tenants.iter().chain(&self.quiet).map(|(id, t)| {
            let v = shown(t.v, t.held, self.scope(&t.group).clock);
            let n = (t.waiting, t.running);
            say_tenant(*id, t.seq, &t.group, v, t.key_clock, n)
        }));
        state.extend(self.keys.iter().map(|(id, k)| {
            let v = shown(k.v, k.held, self.tenant(&k.tenant).unwrap().key_clock);
            say_key(*id, k.seq, k.tenant, v, (k.waiting.len(), k.running))
        }));
        state.sort();
        state
    }

    /// The indexes hold what the records say and nothing else.
    fn check(&self) {
        let (mut ready, mut idle) = (0, 0);
        for (id, k) in &self.keys {
            let t = self.tenant(&k.tenant).expect("its tenant is known");
            match k.seat {
                Seat::Ready(head) => {
                    assert_eq!(k.waiting.first(), Some(&head));
                    assert!(t.ready.contains(&(Standing(k.v), head, *id)));
                    ready += 1;
                }
                Seat::Idle => {
                    assert!(k.waiting.is_empty() && k.running == 0);
                    assert!(t.idle.contains(&(Standing(k.v), *id)));
                    idle += 1;
                }
                Seat::Held => assert!(!k.waiting.is_empty() && self.key_held(id)),
                Seat::Out => assert!(k.waiting.is_empty() && k.running > 0),
            }
        }
        let tenants = || self.tenants.values().chain(self.quiet.values());
        assert_eq!(tenants().map(|t| t.ready.len()).sum::<usize>(), ready);
        assert_eq!(tenants().map(|t| t.idle.len()).sum::<usize>(), idle);
        assert_eq!(tenants().map(|t| t.keys).sum::<usize>(), self.keys.len());
        assert_eq!(tenants().map(|t| t.waiting).sum::<usize>(), self.waiting);
        let groups = || self.groups.values();
        assert_eq!(
            groups().map(|g| g.tenants).sum::<usize>(),
            tenants().count()
        );
        let in_scopes = groups().map(|g| g.scope.quiet.len()).sum::<usize>();
        assert_eq!(in_scopes + self.all.quiet.len(), self.quiet.len());
        for (id, t) in &self.quiet {
            assert!(t.is_quiet());
            assert!(self.scope(&t.group).quiet.contains(&(Standing(t.v), *id)));
        }
        assert!(self.tenants.values().all(|t| !t.is_quiet()));
    }
}

fn id(n: u64) -> Uuid {
    Uuid::from_u128(u128::from(n))
}

/// A small generator, so a failing seed can be run again.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % sides
    }
}

struct Running {
    tenant: Uuid,
    key: Uuid,
    bill: Charged,
    /// Where it goes back to if the claim it runs on is refused.
    claim: Option<Place>,
}

/// How often a random history came upon the rules that are rare.
#[derive(Debug, Default)]
struct Seen {
    picks: usize,
    /// Bills at what a slot stands for instead of the own weight.
    slot_weights: usize,
    /// Grants to one whose turn it was not by standing.
    out_of_turn: usize,
    /// Of those, the ones that took credit from somebody.
    credit_cut: usize,
}

/// Everyone who waits, by the scope they compete in.
fn waiting_standings(order: &PoolOrder, group: &GroupId) -> (Vec<f64>, Vec<f64>) {
    let groups = order.groups.values().filter(|g| g.waiting > 0);
    let tenants = order.tenants.values();
    let tenants = tenants.filter(|t| t.waiting > 0 && t.group == *group);
    (
        groups.map(|g| g.v).collect(),
        tenants.map(|t| t.v).collect(),
    )
}

/// One random history, the same calls on both versions.
fn compare(seed: u64, seen: &mut Seen) {
    let mut dice = Dice(seed * 7_919 + 1);
    let algorithm = match seed % 2 {
        0 => FairshareAlgorithm::Weighted,
        _ => FairshareAlgorithm::Hierarchical,
    };
    let mut order = PoolOrder::new(7, algorithm, 1);
    let mut naive = naive::Naive::new(algorithm);
    let slots = [1, 2, 3, 5, 8, 12][dice.roll(6) as usize];
    let (groups, tenants) = (1 + dice.roll(5), 1 + dice.roll(8));
    let mut waiting: Vec<(Uuid, Place)> = Vec::new();
    let mut running: Vec<Running> = Vec::new();
    let mut home: Vec<u64> = (0..tenants).map(|t| t % groups).collect();
    let mut cap: Vec<usize> = (0..tenants).map(|t| usize::from(t % 3 == 1)).collect();
    let mut weight: Vec<i64> = (0..tenants)
        .map(|t| [100, 100, 37][t as usize % 3])
        .collect();
    let group_weight: Vec<i64> = (0..groups)
        .map(|g| {
            [100 + 50 * g as i64, [10, 100, 1000][dice.roll(3) as usize]][seed as usize / 2 % 2]
        })
        .collect();
    for step in 0..400u64 {
        let says = |what: &str| format!("seed {seed}, step {step}: {what}");
        let cost = 1.0 + dice.roll(1000) as f64;
        match dice.roll(20) {
            0..=8 => {
                let t = dice.roll(tenants);
                match dice.roll(15) {
                    0 => home[t as usize] = dice.roll(groups),
                    1 => cap[t as usize] = dice.roll(3) as usize,
                    2 => weight[t as usize] = 1 + dice.roll(300) as i64,
                    3 => weight[t as usize] = 1_000,
                    _ => {}
                }
                // Now and then a key comes with another tenant's request.
                let of = if dice.roll(12) == 0 {
                    dice.roll(tenants)
                } else {
                    t
                };
                let k = dice.roll(3);
                let member = Member {
                    group: &format!("g{}", home[t as usize]),
                    group_weight: group_weight[home[t as usize] as usize],
                    tenant: id(1 + t),
                    tenant_weight: weight[t as usize],
                    tenant_cap: cap[t as usize],
                    key: id(1000 + of * 10 + k),
                    key_weight: 100 + 30 * k as i64,
                    key_cap: usize::from(k == 1),
                    end_user: None,
                };
                assert_eq!(order.meta(&member), naive.meta(&member));
                let (tenant, key) = (member.tenant, member.key);
                if running.len() < slots && dice.roll(3) == 0 {
                    let bill = order.serve_now(tenant, key, cost);
                    assert_eq!(bill, naive.serve_now(tenant, key, cost), "{}", says("bill"));
                    let claim = None;
                    running.push(Running {
                        tenant,
                        key,
                        bill,
                        claim,
                    });
                } else {
                    // Two in a hundred share their moment.
                    let arrival = step - u64::from(dice.roll(50) == 0).min(step);
                    let place = Place { arrival, id: step };
                    order.enqueue(key, place);
                    naive.enqueue(key, place);
                    waiting.push((key, place));
                }
            }
            9..=13 if running.len() < slots => {
                // Another pool may ask first, with another size.
                let other = 1 + dice.roll(8) as usize;
                assert_eq!(order.peek(other), naive.clone().pick(other));
                // A shared ceiling can leave less than the pool has.
                let slots = slots - dice.roll(3).min(slots as u64 - 1) as usize;
                let picked = order.pick(slots);
                assert_eq!(picked, naive.pick(slots), "{}", says("pick"));
                let Some((tenant, key)) = picked else {
                    continue;
                };
                seen.picks += 1;
                let t = &order.tenants[&tenant];
                let began = [order.groups[&t.group].v, t.v];
                let own = [order.groups[&t.group].weight, t.weight];
                let (groups, tenants) = waiting_standings(&order, &t.group);
                let place = *order.keys[&key].waiting.first().unwrap();
                waiting.retain(|w| *w != (key, place));
                let claim = dice.roll(2) == 0;
                let bill = order.serve(key, place, cost, claim);
                assert_eq!(
                    bill,
                    naive.serve(key, place, cost, claim),
                    "{}",
                    says("bill")
                );
                if algorithm == FairshareAlgorithm::Hierarchical {
                    // Whoever waits may be ahead in credit by so much only.
                    let after = waiting_standings(&order, &bill.group.0);
                    for (i, (before, after)) in
                        [(groups, after.0), (tenants, after.1)].iter().enumerate()
                    {
                        let least = began[i] - CREDIT * cost / bill.weights[i];
                        let says = says("credit");
                        assert!(after.iter().all(|v| *v >= least), "{says}: {after:?}");
                        seen.slot_weights += usize::from(bill.weights[i] > own[i] as f64);
                        seen.out_of_turn += usize::from(before.iter().any(|v| *v < began[i]));
                        seen.credit_cut += usize::from(before.iter().any(|v| *v < least));
                    }
                }
                let claim = claim.then_some(place);
                running.push(Running {
                    tenant,
                    key,
                    bill,
                    claim,
                });
            }
            14..=16 if !running.is_empty() => {
                let i = dice.roll(running.len() as u64) as usize;
                if let Some(place) = running[i].claim.take() {
                    let r = &running[i];
                    if dice.roll(2) == 0 {
                        order.confirm(r.tenant, r.key);
                        naive.confirm(r.tenant, r.key);
                    } else {
                        order.refuse(&r.bill, place, true);
                        naive.refuse(&r.bill, place, true);
                        waiting.push((r.key, place));
                        running.swap_remove(i);
                    }
                } else {
                    let r = running.swap_remove(i);
                    let delta = dice.roll(2000) as f64 - r.bill.cost;
                    assert!(order.settle(&r.bill, delta));
                    naive.settle(&r.bill, delta);
                    order.release(r.tenant, r.key);
                    naive.release(r.tenant, r.key);
                }
            }
            17 if !waiting.is_empty() => {
                let i = dice.roll(waiting.len() as u64) as usize;
                let (key, place) = waiting.swap_remove(i);
                order.leave(key, place);
                naive.leave(key, place);
            }
            18 => match dice.roll(5) {
                0 => {
                    let t = id(1 + dice.roll(tenants));
                    order.block_tenant(t);
                    naive.block(t);
                }
                1 => {
                    let k = id(1000 + dice.roll(tenants) * 10 + dice.roll(3));
                    order.block_key(k);
                    naive.block(k);
                }
                2 => {
                    let divisor = 1 + dice.roll(3) as usize;
                    order.set_divisor(divisor);
                    naive.set_divisor(divisor);
                }
                _ => {
                    order.unblock();
                    naive.unblock();
                }
            },
            19 if dice.roll(3) == 0 => {
                order.forget_quiet_tenants();
                naive.forget_quiet_tenants();
            }
            19 => {
                // A session's next request takes the slot held for it.
                let Some(r) = running.iter().find(|r| r.claim.is_none()) else {
                    continue;
                };
                let (tenant, key) = (r.tenant, r.key);
                let i = waiting.iter().position(|w| w.0 == key);
                let place = i.map(|i| waiting.swap_remove(i).1);
                let bill = order.serve_held(tenant, key, place, cost);
                assert_eq!(bill, naive.serve_held(tenant, key, place, cost));
            }
            _ => {}
        }
        order.check();
        let (indexed, plain) = (order.state(), naive.state());
        let differs = |a: &[String], b: &[String]| -> Vec<String> {
            a.iter().filter(|line| !b.contains(line)).cloned().collect()
        };
        let (only, missing) = (differs(&indexed, &plain), differs(&plain, &indexed));
        assert_eq!(only, missing, "{}", says("indexed and plain"));
    }
}

#[test]
fn a_version_without_indexes_agrees_after_every_call() {
    let seeds = std::env::var("ORDER_SEEDS").map_or(120, |n| n.parse().unwrap());
    let seen = std::thread::scope(|threads| {
        let histories: Vec<_> = (0..4)
            .map(|first| {
                threads.spawn(move || {
                    let mut seen = Seen::default();
                    (first..seeds)
                        .step_by(4)
                        .for_each(|s| compare(s, &mut seen));
                    seen
                })
            })
            .collect();
        let seen = histories.into_iter().map(|h| h.join().unwrap());
        seen.reduce(|a, b| Seen {
            picks: a.picks + b.picks,
            slot_weights: a.slot_weights + b.slot_weights,
            out_of_turn: a.out_of_turn + b.out_of_turn,
            credit_cut: a.credit_cut + b.credit_cut,
        })
        .unwrap()
    });
    println!("{seen:?}");
    assert!(seen.picks > 1_000, "the histories were too quiet: {seen:?}");
    assert!(seen.slot_weights > 50 && seen.out_of_turn > 100 && seen.credit_cut > 20);
}

// ---- rule by rule -----------------------------------------------------------

/// Requests of cost 100 and weights of 100, so each adds one to a standing.
struct Line {
    order: PoolOrder,
    next: u64,
    bills: HashMap<(Uuid, Uuid), Vec<Charged>>,
}

impl Line {
    fn new(algorithm: FairshareAlgorithm) -> Self {
        Line {
            order: PoolOrder::new(7, algorithm, 1),
            next: 0,
            bills: HashMap::new(),
        }
    }

    fn weighted() -> Self {
        Line::new(FairshareAlgorithm::Weighted)
    }

    fn by_group() -> Self {
        Line::new(FairshareAlgorithm::Hierarchical)
    }

    /// `n` requests of `key`, each telling of the tenant's and key's caps.
    fn queue_capped(&mut self, (group, tenant, key): Who, caps: (usize, usize), n: usize) {
        for _ in 0..n {
            self.order.meta(&Member {
                group,
                group_weight: 100,
                tenant: id(tenant),
                tenant_weight: 100,
                tenant_cap: caps.0,
                key: id(key),
                key_weight: 100,
                key_cap: caps.1,
                end_user: None,
            });
            self.next += 1;
            let place = Place {
                arrival: self.next,
                id: self.next,
            };
            self.order.enqueue(id(key), place);
        }
    }

    fn queue(&mut self, who: Who, n: usize) {
        self.queue_capped(who, (0, 0), n);
    }

    /// Serve who is next; the key.
    fn serve_one(&mut self, slots: usize, claim: bool) -> (Uuid, Place) {
        let (tenant, key) = self.order.pick(slots).expect("someone waits");
        let place = *self.order.keys[&key].waiting.first().unwrap();
        let bill = self.order.serve(key, place, 100.0, claim);
        self.bills.entry((tenant, key)).or_default().push(bill);
        (key, place)
    }

    fn serve(&mut self) -> Uuid {
        self.serve_one(1, false).0
    }

    fn end(&mut self, tenant: u64, key: u64) -> Charged {
        self.order.release(id(tenant), id(key));
        let bills = self.bills.get_mut(&(id(tenant), id(key))).unwrap();
        bills.pop().unwrap()
    }

    /// Serve `n` on one slot, each ending before the next.
    fn turns(&mut self, n: usize) -> Vec<Uuid> {
        (0..n)
            .map(|_| {
                let (tenant, key) = self.order.pick(1).expect("someone waits");
                self.serve();
                self.order.release(tenant, key);
                self.bills.clear();
                key
            })
            .collect()
    }

    fn at(&self, tenant: u64) -> f64 {
        self.order.tenant(&id(tenant)).unwrap().v
    }

    fn key_at(&self, key: u64) -> f64 {
        self.order.keys[&id(key)].v
    }
}

/// Group, tenant and key.
type Who = (&'static str, u64, u64);

const A: Who = ("a", 1, 11);
const B: Who = ("b", 2, 21);
const C: Who = ("c", 3, 31);

fn times(served: &[Uuid], key: u64) -> usize {
    served.iter().filter(|k| **k == id(key)).count()
}

/// Equal standings go by who was placed first, never by an id or a map.
#[test]
fn ties_go_by_the_turn_they_were_placed_in() {
    for algorithm in [
        FairshareAlgorithm::Weighted,
        FairshareAlgorithm::Hierarchical,
    ] {
        let mut line = Line::new(algorithm);
        for who in [("z", 9, 99), ("m", 5, 55), ("a", 1, 11)] {
            line.queue(who, 2);
        }
        let order = [id(99), id(55), id(11), id(99), id(55), id(11)];
        assert_eq!(line.turns(6), order, "{algorithm:?}");
    }
}

/// Of one tenant's keys at the same standing, the one that has waited
/// longest goes first.
#[test]
fn equal_keys_go_by_their_oldest_request() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 13), 1);
    line.queue(("a", 1, 12), 1);
    line.queue(("a", 1, 11), 1);
    assert_eq!(line.turns(3), [id(13), id(12), id(11)]);
}

/// The first change for groups: a group has a clock. Used up alone, a pool
/// gives no debt to the group that had it, and a group that comes later has
/// no claim on what was served before.
#[test]
fn a_group_that_comes_late_takes_turns_from_there_on() {
    let mut line = Line::by_group();
    line.queue(A, 200);
    line.turns(100);
    line.queue(B, 100);
    let served = line.turns(20);
    assert_eq!(times(&served, 21), 10, "{served:?}");
}

/// The same for one that has been here before and went away, however long.
#[test]
fn a_group_that_returns_has_saved_nothing_up() {
    let mut line = Line::by_group();
    line.queue(A, 200);
    line.queue(B, 5);
    line.turns(110);
    line.queue(B, 50);
    let served = line.turns(20);
    assert_eq!(times(&served, 21), 10, "{served:?}");
}

/// A burst on an empty pool is not held against the group that made it:
/// four others that arrive then leave it its fifth.
#[test]
fn a_group_keeps_its_part_after_a_burst() {
    let mut line = Line::by_group();
    line.queue(A, 300);
    line.turns(200);
    for (group, t) in [("b", 2), ("c", 3), ("d", 4), ("e", 5)] {
        line.queue((group, t, t * 10 + 1), 100);
    }
    let served = line.turns(50);
    assert_eq!(times(&served, 11), 10, "{served:?}");
}

/// A group gone while ahead stays known for its lead, and comes back with it.
#[test]
fn a_group_ahead_comes_back_ahead() {
    let mut line = Line::by_group();
    line.queue(A, 100);
    line.queue(B, 1);
    line.queue(C, 100);
    let (key, _) = line.serve_one(1, false);
    assert_eq!(key, id(11));
    line.end(1, 11);
    line.serve();
    let bill = line.bills[&(id(2), id(21))][0].clone();
    line.order.settle(&bill, 900.0);
    line.end(2, 21);
    let ahead = line.order.groups["b"].v;
    assert_eq!(ahead, 10.0);
    line.queue(B, 1);
    assert_eq!(line.order.groups["b"].v, ahead);
    let served = line.turns(16);
    assert_eq!(times(&served, 21), 0, "{served:?}");
}

/// The second change for groups: with fewer slots than groups no cap
/// applies, or the same groups would hold the slots for as long as all wait.
#[test]
fn more_groups_than_slots_all_get_their_turn() {
    let mut line = Line::by_group();
    for t in 1..=5 {
        line.queue(
            (["a", "b", "c", "d", "e"][t as usize - 1], t, t * 10 + 1),
            40,
        );
    }
    let mut served = vec![line.serve_one(2, false).0, line.serve_one(2, false).0];
    for turn in 0..98 {
        let key = served[turn];
        let tenant = Uuid::from_u128(key.as_u128() / 10);
        line.order.release(tenant, key);
        served.push(line.serve_one(2, false).0);
    }
    for t in 1..=5 {
        assert_eq!(times(&served, t * 10 + 1), 20, "group {t}: {served:?}");
    }
}

/// The same inside a group, whose part may be smaller than its tenants.
#[test]
fn more_tenants_than_a_groups_slots_all_get_their_turn() {
    let mut line = Line::by_group();
    for t in 1..=5 {
        line.queue(("a", t, t * 10 + 1), 40);
    }
    let mut served = vec![line.serve_one(2, false).0, line.serve_one(2, false).0];
    for turn in 0..98 {
        let key = served[turn];
        let tenant = Uuid::from_u128(key.as_u128() / 10);
        line.order.release(tenant, key);
        served.push(line.serve_one(2, false).0);
    }
    for t in 1..=5 {
        assert_eq!(times(&served, t * 10 + 1), 20, "tenant {t}: {served:?}");
    }
}

/// With a slot for everyone the parts apply as ever: a group that lacks
/// demand lends its slot, and the others stay within theirs otherwise.
#[test]
fn a_part_nobody_uses_is_lent() {
    let mut line = Line::by_group();
    line.queue(A, 10);
    line.queue(B, 1);
    let served: Vec<Uuid> = (0..4).map(|_| line.serve_one(4, false).0).collect();
    assert_eq!(times(&served, 11), 3);
    assert_eq!(times(&served, 21), 1);
}

// ---- parts ------------------------------------------------------------------

/// Contenders that always have requests waiting, each its own group or all of
/// them tenants of one, on a pool whose requests end in the order they began
/// and cost 100 each.
struct Crowd {
    order: PoolOrder,
    weights: Vec<i64>,
    as_groups: bool,
    running: std::collections::VecDeque<(usize, Charged)>,
    next: u64,
}

impl Crowd {
    fn new(weights: &[i64], as_groups: bool) -> Self {
        let mut crowd = Crowd {
            order: PoolOrder::new(7, FairshareAlgorithm::Hierarchical, 1),
            weights: Vec::new(),
            as_groups,
            running: Default::default(),
            next: 0,
        };
        crowd.join(weights);
        crowd
    }

    fn join(&mut self, weights: &[i64]) {
        for weight in weights {
            self.weights.push(*weight);
            for _ in 0..3 {
                self.queue(self.weights.len() - 1);
            }
        }
    }

    fn queue(&mut self, who: usize) {
        let weight = self.weights[who];
        let (group, group_weight, tenant_weight) = if self.as_groups {
            (format!("g{who}"), weight, 1)
        } else {
            ("one".into(), 1, weight)
        };
        self.order.meta(&Member {
            group: &group,
            group_weight,
            tenant: id(who as u64),
            tenant_weight,
            tenant_cap: 0,
            key: id(100 + who as u64),
            key_weight: 1,
            key_cap: 0,
            end_user: None,
        });
        self.next += 1;
        let place = Place {
            arrival: self.next,
            id: self.next,
        };
        self.order.enqueue(id(100 + who as u64), place);
    }

    /// Fill the pool of `slots`; whom each went to.
    fn fill(&mut self, slots: usize) -> Vec<usize> {
        let mut served = Vec::new();
        while self.running.len() < slots {
            let (tenant, key) = self.order.pick(slots).expect("all wait");
            let place = *self.order.keys[&key].waiting.first().unwrap();
            let bill = self.order.serve(key, place, 100.0, false);
            let who = tenant.as_u128() as usize;
            self.running.push_back((who, bill));
            self.queue(who);
            served.push(who);
        }
        served
    }

    fn end_one(&mut self) {
        let (who, _) = self.running.pop_front().expect("one runs");
        self.order.release(id(who as u64), id(100 + who as u64));
    }

    /// The next `n` grants on `slots`, one for each request that ends.
    fn grants(&mut self, slots: usize, n: usize) -> Vec<usize> {
        let mut served = self.fill(slots);
        while served.len() < n {
            self.end_one();
            served.extend(self.fill(slots));
        }
        served
    }

    /// How many grants others had, at most, between two of `who` in `served`.
    fn longest_without(served: &[usize], who: usize) -> usize {
        let gaps = served.split(|w| *w == who).map(<[usize]>::len);
        gaps.max().unwrap()
    }
}

/// Shares in thousandths.
fn shares(served: &[usize], of: usize) -> Vec<usize> {
    let count = |who| served.iter().filter(|w| **w == who).count();
    (0..of)
        .map(|w| (count(w) * 1_000 + served.len() / 2) / served.len())
        .collect()
}

/// A part need not be a whole number of slots: what is left over goes
/// around, by weight. Rounded once and for all it was 667 to 333 for 5:4 on
/// three slots, 500 to 500 for 3:2 on four, and 500, 250, 250 for the third.
#[test]
fn shares_follow_the_weights_when_parts_are_not_whole_slots() {
    for as_groups in [true, false] {
        for (weights, slots, fair) in [
            (vec![5, 4], 3, vec![556, 444]),
            (vec![3, 2], 4, vec![600, 400]),
            // One has a slot for sure, and the others split three.
            (vec![100, 90, 1], 4, vec![395, 355, 250]),
            (vec![500, 50, 100], 8, vec![729, 125, 146]),
            (vec![500, 50, 100], 32, vec![769, 77, 154]),
            (vec![1, 1, 1], 5, vec![333, 333, 333]),
        ] {
            let served = Crowd::new(&weights, as_groups).grants(slots, 6_000);
            let had = shares(&served, weights.len());
            for (had, fair) in had.iter().zip(&fair) {
                let says = format!("{weights:?} on {slots}, groups {as_groups}: {had} of {fair}");
                assert!(had.abs_diff(*fair) <= 2, "{says}");
            }
        }
    }
}

/// However little one weighs, one slot is its own for as long as there is
/// one for everyone.
#[test]
fn everyone_keeps_a_slot_whatever_it_weighs() {
    for as_groups in [true, false] {
        for (weights, slots) in [(vec![1_000, 1], 8), (vec![1_000, 300, 1, 1], 5)] {
            let mut crowd = Crowd::new(&weights, as_groups);
            crowd.fill(slots);
            for _ in 0..2_000 {
                let small = crowd
                    .running
                    .iter()
                    .filter(|(who, _)| *who == weights.len() - 1);
                assert_eq!(small.count(), 1, "{weights:?} on {slots}");
                crowd.end_one();
                crowd.fill(slots);
            }
        }
    }
}

/// The bound that matters: when there are suddenly fewer slots than
/// contenders, the lead somebody had from its part does not shut it out.
/// It waits for about one of its own requests' worth, however long the parts
/// applied before. With parts in whole slots, 5:4 on three slots was not
/// served for 30% of the time before, 900 grants after 3,000.
#[test]
fn nobody_is_shut_out_for_what_parts_gave_it_before() {
    let cases: [(&[i64], usize, usize, &[i64]); 7] = [
        (&[5, 4], 3, 1, &[]),
        (&[500, 50], 8, 1, &[]),
        (&[1_000, 1], 8, 1, &[]),
        (&[100, 100, 100, 37], 5, 2, &[]),
        (&[500, 400], 3, 3, &[100, 100]),
        (&[100, 100, 100, 37], 4, 4, &[100, 100]),
        (&[1_000, 10], 8, 8, &[100; 7]),
    ];
    for as_groups in [true, false] {
        for (weights, slots, then, late) in cases {
            for before in [50, 3_000] {
                let mut crowd = Crowd::new(weights, as_groups);
                crowd.grants(slots, before);
                while !crowd.running.is_empty() {
                    crowd.end_one();
                }
                crowd.join(late);
                let total: i64 = crowd.weights.iter().sum();
                let served = crowd.grants(then, 1_500);
                for (who, weight) in crowd.weights.iter().enumerate() {
                    // What the others are due for one of its requests, and
                    // a request of each on top.
                    let own_turn = ((total - weight) / weight) as usize;
                    let most = own_turn + crowd.weights.len() + slots;
                    let gap = Crowd::longest_without(&served, who);
                    assert!(
                        gap <= most.min(1_500),
                        "{who} of {weights:?} on {slots}, then {then} and {late:?}, \
                         groups {as_groups}: {gap} grants without it after {before}"
                    );
                }
            }
        }
    }
}

/// The same when the pool's room changes all the time, as under a ceiling
/// shared with other models. Parts of the larger pool then give one a turn
/// after each time the smaller one held it back, always the same one, and
/// only [`CREDIT`] keeps that from adding up: its lead is worth nine requests
/// at most, the one it was given included, whatever happened before.
/// Without it the first case waits for 250 grants after 1,000 rounds and
/// for 1,000 after 4,000.
#[test]
fn a_pool_that_keeps_changing_shuts_nobody_out_either() {
    /// The room and the requests that end, round by round.
    type Rounds = &'static [(usize, usize)];
    let cases: [(&[i64], Rounds); 5] = [
        (&[100, 200], &[(5, 2), (2, 2)]),
        (&[200, 50], &[(5, 1), (4, 2), (1, 1), (3, 1)]),
        (&[10, 50, 100], &[(6, 1), (1, 2), (3, 2)]),
        (&[100, 200, 200, 1_000], &[(1, 1), (4, 2), (6, 2), (2, 1)]),
        (
            &[50, 100, 200, 200, 200],
            &[(8, 1), (4, 1), (6, 2), (7, 1), (8, 1)],
        ),
    ];
    for as_groups in [true, false] {
        for (weights, rounds) in cases {
            for before in [300, 3_000] {
                let mut crowd = Crowd::new(weights, as_groups);
                for (room, ends) in rounds.iter().cycle().take(before) {
                    crowd.fill(*room);
                    (0..*ends).for_each(|_| crowd.end_one());
                }
                while !crowd.running.is_empty() {
                    crowd.end_one();
                }
                let served = crowd.grants(1, 1_500);
                let total: i64 = weights.iter().sum();
                for (who, weight) in weights.iter().enumerate() {
                    let own_turn = (total - weight) as usize / *weight as usize;
                    let most = (CREDIT as usize + 1) * own_turn + 2 * weights.len();
                    let gap = Crowd::longest_without(&served, who);
                    let says = format!("{who} of {weights:?}, groups {as_groups}");
                    assert!(gap <= most, "{says}: {gap} grants after {before} rounds");
                }
            }
        }
    }
}

/// One whose requests run on and on, and have not been billed for it yet,
/// stands low all the time. It has its part rounded up and no more.
#[test]
fn requests_that_never_end_take_no_more_than_a_part_rounded_up() {
    for as_groups in [true, false] {
        let mut crowd = Crowd::new(&[1; 10], as_groups);
        crowd.fill(19);
        for _ in 0..500 {
            // Everyone's requests end but those of the first.
            let at = crowd.running.iter().position(|(who, _)| *who != 0).unwrap();
            let (who, bill) = crowd.running.remove(at).unwrap();
            crowd.order.settle(&bill, 100.0);
            crowd.order.release(id(who as u64), id(100 + who as u64));
            crowd.fill(19);
            let first = crowd.running.iter().filter(|(who, _)| *who == 0).count();
            assert!(first <= 2, "{first} slots, groups {as_groups}");
        }
    }
}

/// The tenants of a group split the slots it is sure of. One it has now and
/// then beyond those does not take the small one's slot, nor give anyone a
/// lead: group a is due 6.67 of ten here.
#[test]
fn an_odd_slot_of_a_group_goes_around_among_its_tenants() {
    let mut line = Line::by_group();
    let who = [
        ("a", 1, 11, 300),
        ("a", 2, 21, 50),
        ("a", 3, 31, 1_000),
        ("b", 4, 41, 100),
    ];
    let queue = |line: &mut Line, (group, tenant, key, weight): (&'static str, u64, u64, i64)| {
        line.order.meta(&Member {
            group,
            group_weight: if group == "a" { 200 } else { 100 },
            tenant: id(tenant),
            tenant_weight: weight,
            tenant_cap: 0,
            key: id(key),
            key_weight: 1,
            key_cap: 0,
            end_user: None,
        });
        line.next += 1;
        let (arrival, id_) = (line.next, line.next);
        line.order.enqueue(id(key), Place { arrival, id: id_ });
    };
    for one in who {
        (0..3).for_each(|_| queue(&mut line, one));
    }
    let mut served = Vec::new();
    for turn in 0..12_000 {
        if turn >= 10 {
            let key: Uuid = served[turn - 10];
            line.order.release(Uuid::from_u128(key.as_u128() / 10), key);
        }
        let (key, _) = line.serve_one(10, false);
        let one = who.iter().find(|w| id(w.2) == key).unwrap();
        queue(&mut line, *one);
        served.push(key);
    }
    let share = |key: u64| times(&served, key) as f64 / 12_000.0;
    // The small one has a slot, and the other two 300 to 1,000 of the rest.
    let rest = 0.6667 - 0.1;
    for (key, fair) in [(21, 0.1), (11, rest * 0.2308), (31, rest * 0.7692)] {
        let had = share(key);
        assert!((had - fair).abs() < 0.012, "{key}: {had:.4} of {fair:.4}");
    }
}

/// A slot somebody has only because everyone is sure of one costs it what a
/// slot costs the others, and its own weight counts from the second one on.
#[test]
fn a_slot_for_sure_is_billed_at_what_a_slot_stands_for() {
    let mut crowd = Crowd::new(&[700, 1], true);
    crowd.fill(8);
    let bill = |crowd: &Crowd, of: usize| {
        let mut bills = crowd.running.iter().filter(|(who, _)| *who == of);
        bills.next().unwrap().1.weights[0]
    };
    assert_eq!((bill(&crowd, 0), bill(&crowd, 1)), (700.0, 100.0));
    // With one slot for the two of them nobody is sure of any.
    while !crowd.running.is_empty() {
        crowd.end_one();
    }
    while crowd.running.iter().all(|(who, _)| *who != 1) {
        if !crowd.running.is_empty() {
            crowd.end_one();
        }
        crowd.fill(1);
    }
    assert_eq!(bill(&crowd, 1), 1.0);
}

/// The clock can sit ahead of everyone who waits, once a bill is settled
/// lower. An arrival then starts level with the lowest of them, not behind.
#[test]
fn an_arrival_starts_at_the_lowest_one_waiting_when_the_clock_is_ahead() {
    let mut line = Line::weighted();
    line.queue(A, 50);
    line.queue(("a", 1, 12), 50);
    line.queue(("a", 2, 21), 50);
    for _ in 0..30 {
        line.serve();
    }
    // What tenant 1 and its first key had running turns out to be cheap.
    let bills = line.bills.remove(&(id(1), id(11))).unwrap();
    for bill in &bills {
        assert!(line.order.settle(bill, -99.0));
    }
    let tenants = line.at(1);
    assert!(line.order.all.clock > tenants + 5.0);
    line.queue(("a", 3, 31), 1);
    assert_eq!(line.at(3), tenants);
    let keys = line.key_at(11);
    assert!(line.order.tenant(&id(1)).unwrap().key_clock > keys + 5.0);
    line.queue(("a", 1, 13), 1);
    assert_eq!(line.key_at(13), keys);
}

/// Credit while held at a cap: none, for a key, a tenant and a group alike.
#[test]
fn a_cap_saves_up_no_credit() {
    let mut line = Line::by_group();
    line.queue_capped(A, (1, 0), 40);
    line.queue(B, 100);
    line.serve_one(8, false);
    for _ in 0..30 {
        line.serve_one(8, false);
        if line.bills.contains_key(&(id(2), id(21))) {
            line.end(2, 21);
        }
    }
    // Group a was held all along; it starts again level with b.
    line.end(1, 11);
    let served = line.turns(20);
    assert_eq!(times(&served, 11), 10, "{served:?}");
}

/// A long answer of one held at its cap still counts: it is billed on top
/// of where the clock has brought it, not swallowed by that.
#[test]
fn a_bill_settled_while_held_counts_from_the_clock() {
    let mut line = Line::weighted();
    line.queue_capped(("a", 1, 11), (1, 0), 5);
    line.queue(("a", 2, 21), 50);
    line.serve();
    for _ in 0..20 {
        line.serve();
    }
    let clock = line.order.all.clock;
    assert!(clock > 15.0);
    let bill = line.bills[&(id(1), id(11))][0].clone();
    assert!(line.order.settle(&bill, 400.0));
    assert_eq!(line.at(1), clock + 4.0);
}

/// Caps only reached by claims still out hold nobody: a raise could not be
/// undone if they are refused.
#[test]
fn a_claim_still_out_does_not_make_its_tenant_held() {
    let mut line = Line::weighted();
    line.queue_capped(("a", 1, 11), (1, 1), 2);
    line.queue(("a", 2, 21), 9);
    let (key, place) = line.serve_one(8, true);
    assert_eq!(key, id(11));
    for _ in 0..4 {
        assert_eq!(line.serve_one(8, false).0, id(21));
    }
    assert!(!line.order.is_held(&id(1)));
    let bill = line.bills[&(id(1), id(11))][0].clone();
    line.order.refuse(&bill, place, true);
    assert_eq!((line.at(1), line.key_at(11)), (0.0, 0.0));
    assert_eq!(line.order.keys[&id(11)].waiting.first(), Some(&place));
}

/// Confirmed, it does hold them.
#[test]
fn a_confirmed_claim_counts_against_the_caps() {
    let mut line = Line::weighted();
    line.queue_capped(("a", 1, 11), (1, 0), 2);
    line.serve_one(8, true);
    assert!(!line.order.is_held(&id(1)));
    line.order.confirm(id(1), id(11));
    assert!(line.order.is_held(&id(1)));
}

/// What the shared backend refused for a cap in the cluster waits until
/// something is freed there.
#[test]
fn a_blocked_tenant_or_key_is_passed_over() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 2);
    line.queue(("a", 1, 12), 2);
    line.queue(("a", 2, 21), 2);
    line.order.block_key(id(11));
    assert_eq!(line.order.pick(1), Some((id(1), id(12))));
    line.order.block_tenant(id(1));
    assert_eq!(line.order.pick(1), Some((id(2), id(21))));
    line.order.unblock();
    assert_eq!(line.order.pick(1), Some((id(1), id(11))));
}

/// Bills reach only the records they were made out to. A key that moved, or
/// a tenant that changed groups, has been placed again since: neither the
/// refund nor the settlement of an old bill follows it there.
#[test]
fn an_old_bill_does_not_follow_a_key_or_tenant_that_moved() {
    let mut line = Line::by_group();
    line.queue(A, 3);
    line.queue(("b", 2, 21), 3);
    line.queue(("b", 4, 41), 1);
    let (_, place) = line.serve_one(8, true);
    line.serve_one(8, false);
    let (claimed, running) = (
        line.bills[&(id(1), id(11))][0].clone(),
        line.bills[&(id(2), id(21))][0].clone(),
    );
    // Key 11 goes to tenant 2, and tenant 2 to group c.
    line.queue(("c", 2, 11), 1);
    let (key, tenant) = (line.key_at(11), line.at(2));
    line.order.refuse(&claimed, place, true);
    assert_eq!((line.key_at(11), line.at(2)), (key, tenant));
    assert!(line.order.settle(&running, 700.0));
    assert_eq!((line.key_at(11), line.at(2)), (key, tenant));
    // The key that stayed and the group that was billed do take it.
    assert_eq!(line.key_at(21), 8.0);
    assert_eq!(line.order.groups["b"].v, 8.0);
}

/// Weights at the time of the bill apply to its refund, so it takes back
/// exactly what it added.
#[test]
fn a_refund_after_a_weight_change_takes_back_what_was_billed() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 3);
    line.queue(("a", 2, 21), 3);
    let (_, place) = line.serve_one(8, true);
    let bill = line.bills[&(id(1), id(11))][0].clone();
    line.order.meta(&Member {
        group: "a",
        group_weight: 300,
        tenant: id(1),
        tenant_weight: 400,
        tenant_cap: 0,
        key: id(11),
        key_weight: 250,
        key_cap: 0,
        end_user: None,
    });
    assert_eq!((line.at(1), line.key_at(11)), (1.0, 1.0));
    line.order.refuse(&bill, place, true);
    assert_eq!((line.at(1), line.key_at(11)), (0.0, 0.0));
}

/// A tenant that changes groups takes a refused claim along; the group it
/// joins had nothing waiting, so it is an arrival there.
#[test]
fn a_group_that_gets_a_refused_claim_starts_at_the_clock() {
    let mut line = Line::by_group();
    // B's group is known, for the lead it has, and far behind soon.
    line.queue(B, 1);
    line.queue(A, 1);
    line.queue(C, 60);
    line.serve_one(8, false);
    let (key, place) = line.serve_one(8, true);
    assert_eq!(key, id(11));
    let bill = line.bills[&(id(1), id(11))][0].clone();
    for _ in 0..40 {
        line.serve_one(8, false);
    }
    assert!(line.order.group_clock > 30.0);
    let other = line.order.meta(&Member {
        group: "b",
        group_weight: 100,
        tenant: id(1),
        tenant_weight: 100,
        tenant_cap: 0,
        key: id(11),
        key_weight: 100,
        key_cap: 0,
        end_user: None,
    });
    assert_eq!(other, None);
    assert!(line.order.groups["b"].v < 2.0, "nothing waits in it yet");
    line.order.refuse(&bill, place, true);
    assert_eq!(line.order.groups["b"].v, line.order.group_clock);
}

/// Neither a refused claim nor a key that changes tenants again and again
/// keeps a tenant known that has nothing left here.
#[test]
fn refused_claims_and_moves_leave_no_tenant_behind() {
    let mut line = Line::weighted();
    line.queue(("a", 2, 21), 5);
    line.queue(("a", 1, 11), 1);
    line.serve();
    let (key, place) = line.serve_one(1, true);
    assert_eq!(key, id(11));
    let bill = line.bills[&(id(1), id(11))][0].clone();
    line.order.refuse(&bill, place, true);
    for tenant in [3, 1, 3, 4] {
        line.queue(("a", tenant, 11), 1);
    }
    let places: Vec<Place> = line.order.keys[&id(11)].waiting.iter().copied().collect();
    for place in places {
        line.order.leave(id(11), place);
    }
    let known: Vec<&Uuid> = line
        .order
        .tenants
        .keys()
        .chain(line.order.quiet.keys())
        .collect();
    assert_eq!(known, [&id(2)]);
}

/// Under the weighted algorithm groups do not compete, so a tenant keeps its
/// standing when it changes groups, and what it was billed stays its own.
#[test]
fn a_weighted_tenant_keeps_its_bills_across_groups() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 3);
    line.queue(("a", 2, 21), 3);
    line.serve();
    let bill = line.bills[&(id(1), id(11))][0].clone();
    line.queue(("b", 1, 11), 1);
    assert_eq!(line.at(1), 1.0);
    line.order.settle(&bill, 200.0);
    assert_eq!(line.at(1), 3.0);
}

/// Requests that change tenants inside one group did not arrive there.
#[test]
fn a_key_moving_inside_a_group_does_not_raise_the_group() {
    let mut line = Line::by_group();
    line.queue(A, 2);
    line.queue(C, 60);
    // Group a is behind: what it was billed is taken back.
    line.serve();
    let bill = line.end(1, 11);
    line.order.settle(&bill, -5_000.0);
    for _ in 0..9 {
        line.order.charge(id(3), id(31), 100.0, false);
    }
    let behind = line.order.groups["a"].v;
    assert!(behind < line.order.group_clock);
    line.queue(("a", 4, 11), 1);
    assert_eq!(line.order.groups["a"].v, behind);
    assert_eq!(line.order.tenant(&id(1)).map(|t| t.waiting), None);
}

/// A bill of another ledger, or of a tenant no longer known, changes
/// nothing; the first says so.
#[test]
fn a_bill_of_another_ledger_is_turned_down() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 1);
    line.queue(("a", 2, 21), 2);
    line.serve();
    let bill = line.bills[&(id(1), id(11))][0].clone();
    let before = line.order.state();
    let elsewhere = Charged {
        ledger: 8,
        ..bill.clone()
    };
    assert!(!line.order.settle(&elsewhere, 100.0));
    assert_eq!(line.order.state(), before);
    let gone = Charged {
        tenant: (id(77), 1),
        key: (id(78), 1),
        group: ("gone".into(), 1),
        ..bill
    };
    assert!(line.order.settle(&gone, 100.0));
    assert_eq!(line.order.state(), before);
}

/// End-user keys come by the thousand, once each. They take turns with a
/// busy key and leave nothing behind.
#[test]
fn keys_seen_once_leave_no_record_and_keep_their_turn() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 4_000);
    let mut busy = 0;
    for n in 0..3_000 {
        if n % 2 == 0 {
            line.queue(("a", 1, 100_000 + n), 1);
        }
        busy += times(&line.turns(1), 11);
    }
    assert!((1_490..=1_510).contains(&busy), "{busy}");
    assert!(line.order.keys.len() <= 3, "{}", line.order.keys.len());
}

/// Keys kept for their lead are bounded; the ones with the least go.
#[test]
fn idle_keys_ahead_are_bounded_and_the_smallest_leads_go() {
    let mut line = Line::weighted();
    let n = MAX_IDLE_KEYS_PER_TENANT as u64 + 40;
    line.queue(("a", 1, 11), 1);
    for k in 0..n {
        line.queue(("a", 1, 1_000 + k), 1);
    }
    line.serve();
    for k in 0..n {
        let (key, _) = line.serve_one(1, false);
        assert_eq!(key, id(1_000 + k));
        let bill = line.end(1, 1_000 + k);
        // Told apart by what they really took, the later the more.
        line.order.settle(&bill, 100.0 * (k + 1) as f64);
    }
    let t = line.order.tenant(&id(1)).unwrap();
    assert_eq!(t.idle.len(), MAX_IDLE_KEYS_PER_TENANT);
    assert_eq!(t.keys, line.order.keys.len());
}

/// The same for quiet tenants, a batch at a time.
#[test]
fn quiet_tenants_ahead_are_bounded_and_the_smallest_leads_go() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 2);
    let n = MAX_QUIET_TENANTS as u64 + 1;
    for t in 0..n {
        line.queue(("a", 100 + t, 10_000 + t), 1);
    }
    line.serve();
    for t in 0..n {
        assert_eq!(line.serve(), id(10_000 + t));
        let mut bill = line.bills.remove(&(id(100 + t), id(10_000 + t))).unwrap();
        line.order.settle(&bill.remove(0), 100.0 * (n - t) as f64);
    }
    for t in 0..n {
        line.order.release(id(100 + t), id(10_000 + t));
    }
    let left = MAX_QUIET_TENANTS + 1 - QUIET_TENANT_EVICT_BATCH;
    assert_eq!(line.order.quiet.len(), left);
    assert!(
        line.order.tenant(&id(100)).is_some(),
        "the largest lead stays"
    );
    assert!(line.order.tenant(&id(100 + n - 1)).is_none());
    line.order.check();
}

/// However many idle keys have been caught up with at once, one grant
/// forgets a few, and the next ones the rest.
#[test]
fn a_grant_forgets_a_few_idle_keys_at_a_time() {
    let mut line = Line::weighted();
    line.queue(("a", 1, 11), 60);
    line.serve();
    let many = 100;
    for k in 0..many {
        line.queue(("a", 1, 10_000 + k), 1);
    }
    for _ in 0..=many {
        line.serve();
    }
    for k in 0..many {
        let bill = line.bills[&(id(1), id(10_000 + k))][0].clone();
        line.order.settle(&bill, 500.0);
        line.order.release(id(1), id(10_000 + k));
    }
    let idle = |line: &Line| line.order.tenants[&id(1)].idle.len();
    assert_eq!(idle(&line), many as usize);
    while idle(&line) == many as usize {
        line.serve();
    }
    let mut left = many as usize - FORGET_PER_GRANT;
    assert_eq!(idle(&line), left);
    while left > 0 {
        line.serve();
        let now = idle(&line);
        assert_eq!(left - now, left.min(FORGET_PER_GRANT), "from {left}");
        left = now;
    }
}

/// A tenant that goes quiet while ahead keeps the lead one of its keys has
/// over another, though others are served past it before it comes back.
#[test]
fn a_quiet_tenants_keys_keep_their_leads_until_the_housekeeping() {
    for housekeeping in [false, true] {
        let mut line = Line::weighted();
        line.queue(("a", 1, 11), 1);
        line.queue(("a", 1, 12), 1);
        line.queue(("a", 2, 21), 60);
        line.serve();
        let long = line.bills[&(id(1), id(11))][0].clone();
        line.order.settle(&long, 900.0);
        line.serve_one(1, false);
        while line.order.keys[&id(12)].waiting() > 0 {
            line.serve();
        }
        line.end(1, 11);
        line.end(1, 12);
        for _ in 0..30 {
            line.serve();
        }
        assert!(line.at(1) < line.order.all.clock, "passed by the clock");
        if housekeeping {
            line.order.forget_quiet_tenants();
            assert!(line.order.tenant(&id(1)).is_none());
        }
        // The key ahead asks first; only its lead puts it second.
        line.queue(("a", 1, 11), 1);
        line.queue(("a", 1, 12), 1);
        let served = line.turns(6);
        let first = served.iter().find(|k| **k != id(21));
        assert_eq!(first, Some(&id(if housekeeping { 11 } else { 12 })));
    }
}

/// Housekeeping that forgets the last tenants of a group, and the group with
/// them. The level of a group can reach several at once, when the one that
/// kept it down has left.
#[test]
fn housekeeping_may_forget_a_whole_group_at_once() {
    let mut line = Line::by_group();
    for (t, n) in [(1, 1), (2, 1), (3, 2)] {
        line.queue(("a", t, t * 10 + 1), n);
    }
    line.queue(("b", 4, 41), 60);
    let served: Vec<Uuid> = (0..6).map(|_| line.serve()).collect();
    assert_eq!(times(&served, 41), 3, "{served:?}");
    // The clock is at one, tenant 3 waits far below it, and the other two
    // go quiet in between.
    for (t, delta) in [(1, -50.0), (2, -50.0), (3, -90.0)] {
        let bill = line.bills[&(id(t), id(t * 10 + 1))][0].clone();
        line.order.settle(&bill, delta);
    }
    for t in 1..=3 {
        line.end(t, t * 10 + 1);
    }
    assert_eq!(line.order.quiet.len(), 2);
    let place = *line.order.keys[&id(31)].waiting.first().unwrap();
    line.order.leave(id(31), place);
    for _ in 0..5 {
        line.serve();
    }
    line.order.forget_quiet_tenants();
    assert_eq!(line.order.quiet.len(), 0);
    assert!(!line.order.groups.contains_key("a"));
    line.order.check();
}

/// Caps are divided among the gateways when they do not share their counts.
#[test]
fn a_cap_is_divided() {
    let mut line = Line::weighted();
    line.queue_capped(("a", 1, 11), (4, 0), 9);
    line.order.set_divisor(2);
    line.serve();
    line.serve();
    assert_eq!(line.order.pick(8), None);
    line.order.set_divisor(1);
    assert_eq!(line.order.pick(8), Some((id(1), id(11))));
}
