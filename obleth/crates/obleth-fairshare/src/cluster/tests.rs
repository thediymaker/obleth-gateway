use super::*;

mod simulation;

const H: FairshareAlgorithm = FairshareAlgorithm::Hierarchical;
const W: FairshareAlgorithm = FairshareAlgorithm::Weighted;

pub(super) fn id(n: u64) -> Uuid {
    Uuid::from_u128(u128::from(n))
}

/// A small generator, so a failing seed can be run again.
pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % sides
    }

    pub(super) fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.roll(of.len() as u64) as usize].clone()
    }

    /// Between 0 and 1.
    pub(super) fn part(&mut self) -> f64 {
        self.roll(1 << 20) as f64 / f64::from(1 << 20)
    }
}

impl ClusterOrder {
    /// A slot was given: no limit is passed by that. `new`: it had not been
    /// somebody's before, who may have got it when there were too many.
    pub(super) fn has_served(&mut self, grant: &OrderGrant, new: bool) {
        self.served.push((grant.pool.clone(), grant.id));
        if !new {
            return;
        }
        let pool = grant.pool.as_str();
        let p = &self.pools[pool];
        let count = |field: String| self.counts.total(&field);
        let c = &p.config;
        assert!(self.counts.total(GLOBAL_FIELD) <= c.global_cap);
        let t = p.order.tenant(&grant.tenant).unwrap();
        assert!(
            t.cap == 0 || count(tenant_field(pool, &grant.tenant)) <= t.cap,
            "{grant:?} passes the cap {}: {:?}",
            t.cap,
            self.counts.held
        );
        let k = &p.order.keys[&grant.key];
        assert!(k.cap == 0 || count(key_field(pool, &grant.key)) <= k.cap);
        let (used, other) = (count(pool_field(pool)), sibling(pool));
        if is_background(pool) {
            let interactive = other.map_or(0, |o| count(pool_field(&o)));
            assert!(used <= c.cap.max(grant.slots), "background over its share");
            assert!(count(requests_field(pool)) + interactive <= c.model_cap);
        } else {
            let background = other.map_or(0, |o| count(requests_field(&o)));
            assert!(used + background <= c.cap, "{pool} is over its size");
        }
    }

    /// The books balance: the totals are what gateways, sessions' holds and
    /// offers hold, and every record that says so in another way agrees.
    pub(super) fn check(&self) {
        let mut sum: HashMap<String, usize> = HashMap::new();
        for held in self.counts.held.values() {
            for (field, n) in held {
                *sum.entry(field.clone()).or_default() += n;
            }
        }
        assert_eq!(
            sum, self.counts.totals,
            "totals are the sum of what is held"
        );
        let offers = self.offers.iter().flat_map(|(g, o)| {
            let ids = o.keys().map(move |id| offer_id(g, *id));
            ids.collect::<Vec<_>>()
        });
        for id in offers {
            assert!(self.holds.contains_key(&id), "an offer has its slot");
        }
        for id in self.holds.keys() {
            assert!(self.counts.held.contains_key(&hold_owner(id)));
        }
        let mut waiting: HashMap<&str, usize> = HashMap::new();
        for ((gateway, line), waits) in &self.waits {
            assert!(!waits.is_empty());
            let current = self.lines.get(gateway).is_some_and(|l| l.line == *line);
            let old = self.voided.contains(&(gateway.clone(), *line));
            assert!(current || old, "somebody sweeps every line");
            for (id, w) in waits {
                *waiting.entry(&w.pool).or_default() += 1;
                let t = &self.pools[&w.pool].tickets[&w.place.id];
                assert_eq!((&t.gateway, t.line, t.id), (gateway, *line, *id));
                assert!(!self.offered(gateway, *id), "in line and on offer");
            }
        }
        for (id, ticket) in &self.hold_tickets {
            let line = (ticket.gateway.clone(), ticket.line);
            let w = &self.waits[&line][&ticket.id];
            assert_eq!(w.hold.as_ref(), Some(id));
        }
        for (pool, p) in &self.pools {
            p.order.check();
            let n = waiting.get(pool.as_str()).copied().unwrap_or(0);
            assert_eq!(n, p.order.waiting());
            assert_eq!(n, p.tickets.len());
            for (id, t) in p.order.tenants.iter().chain(&p.order.quiet) {
                assert_eq!(t.running, self.counts.total(&tenant_field(pool, id)));
            }
            for (id, k) in &p.order.keys {
                assert_eq!(k.running, self.counts.total(&key_field(pool, id)));
            }
        }
    }

    /// Nothing is left of anything but the gateways, and who finished when.
    pub(super) fn is_drained(&self) -> bool {
        self.counts.totals.is_empty()
            && self.counts.held.is_empty()
            && self.pools.is_empty()
            && self.waits.is_empty()
            && self.voided.is_empty()
            && self.offers.is_empty()
            && self.holds.is_empty()
            && self.hold_tickets.is_empty()
            && self.starving.is_empty()
            && self.due.is_empty()
            && self.at_ceiling.iter().all(Vec::is_empty)
    }
}

// ---- how many gateways there are does not matter -----------------------------

/// One random history with its requests spread over `gateways`, who answer
/// their pokes at once; the requests in the order they got a slot.
fn play(seed: u64, gateways: u64) -> Vec<(String, u64)> {
    let mut dice = Dice(seed * 7_919 + 1);
    let algorithm = dice.one(&[H, W]);
    let cap = dice.one(&[1, 2, 5, 12]);
    let global_cap = dice.one(&[3, 99]);
    let model = OrderConfig {
        cap,
        model_cap: cap,
        floor: 1,
        global_cap,
        global_share: global_cap,
    };
    let share = OrderConfig {
        cap: (cap / 2).max(1),
        ..model.clone()
    };
    let mut c = ClusterOrder::default();
    let by = |g: u64| OrderCaller {
        gateway: format!("gw{g}"),
        algorithm,
        epoch: 1,
    };
    for g in 0..gateways {
        c.set_listening(&by(g).gateway, true);
        c.heartbeat(&by(g).gateway, algorithm, 0, 1_000_000);
        c.reconcile(&by(g), 0, &[], false).unwrap();
    }
    let (mut now, mut last) = (0, 0);
    let mut running: BTreeMap<u64, (u64, OrderGrant)> = BTreeMap::new();
    for _ in 0..600 {
        now += dice.roll(5);
        let waiting = last - c.served.len() as u64;
        let (g, answer) = if dice.roll(100) < 52 && waiting < 60 {
            last += 1;
            let g = last % gateways;
            let pool = dice.one(&["m:m", "m:m", "b:m"]);
            let t = dice.roll(4);
            let group = if t == 3 {
                dice.roll(2)
            } else {
                u64::from(t < 2)
            };
            let w = OrderWaiter {
                id: last,
                line: 0,
                age_ms: 0,
                cost: dice.one(&[10.0, 1000.0]),
                slots: 1,
                group: ["x", "y"][group as usize].into(),
                group_weight: 1 + i64::from(t < 2),
                tenant: id(1 + t),
                tenant_weight: if t == 2 { dice.one(&[1, 1, 3]) } else { 1 },
                tenant_cap: if t == 1 { dice.one(&[0, 2]) } else { 0 },
                key: id(10 * (1 + t) + dice.roll(2)),
                key_weight: 1,
                key_cap: 0,
                hold: None,
            };
            let config = if pool == "m:m" { &model } else { &share };
            (g, c.arrive(&by(g), now, pool, config, &[w]))
        } else if !running.is_empty() {
            let i = dice.roll(running.len() as u64) as usize;
            let ended = *running.keys().nth(i).unwrap();
            let (g, grant) = running.remove(&ended).unwrap();
            let held_ms = dice.part() * 100.0;
            let cost = grant.charged.cost;
            let end = OrderEnd::Settle { held_ms, cost };
            (g, c.release(&by(g), now, &back(&grant, end)))
        } else {
            continue;
        };
        let answered = answer.unwrap();
        assert!(!answered.more);
        let mut grants: Vec<(u64, OrderGrant)> = answered
            .grants
            .into_iter()
            .map(|grant| (g, grant))
            .collect();
        for (poked, _) in c.take_pokes() {
            let g = poked[2..].parse().unwrap();
            let answer = c.poll(&by(g), now, &[], &[], 0, &[]).unwrap();
            grants.extend(answer.grants.into_iter().map(|grant| (g, grant)));
        }
        // By their place in the history: with one gateway the grants of a
        // call are in that order, with more each has its own part of them.
        running.extend(grants.into_iter().map(|(g, grant)| (grant.id, (g, grant))));
        c.check();
    }
    c.served
}

pub(super) fn back(grant: &OrderGrant, end: OrderEnd) -> OrderRelease {
    OrderRelease {
        pool: grant.pool.clone(),
        tenant: grant.tenant,
        key: grant.key,
        slots: grant.slots,
        charged: grant.charged.clone(),
        end,
        hold: None,
    }
}

/// Run `history` for the seeds up to `most` (`OBLETH_TEST_CLUSTER_SEEDS` for more), on a
/// few threads.
pub(super) fn all_seeds<T: Send>(most: u64, history: impl Fn(u64) -> T + Sync) -> Vec<T> {
    let most = std::env::var("OBLETH_TEST_CLUSTER_SEEDS").map_or(most, |n| n.parse().unwrap());
    let history = &history;
    std::thread::scope(|threads| {
        let runs: Vec<_> = (0..8)
            .map(|first| {
                let seeds = (first..most).step_by(8);
                threads.spawn(move || seeds.map(history).collect::<Vec<T>>())
            })
            .collect();
        runs.into_iter().flat_map(|r| r.join().unwrap()).collect()
    })
}

#[test]
fn one_two_and_five_gateways_decide_alike() {
    let decisions = all_seeds(48, |seed| {
        let one = play(seed, 1);
        for gateways in [2, 5] {
            assert_eq!(
                play(seed, gateways),
                one,
                "seed {seed}, {gateways} gateways"
            );
        }
        one.len()
    });
    let decisions: usize = decisions.into_iter().sum();
    println!("{decisions} decisions");
    assert!(decisions > 6_000, "the histories were too quiet");
}

// ---- rule by rule -----------------------------------------------------------

const POOL: &str = "m:m";

/// A cluster of gateways named `a`, `b`, ... that all hear their pokes.
struct Scene {
    c: ClusterOrder,
    now: u64,
    config: OrderConfig,
    last: u64,
}

impl Scene {
    fn new(gateways: &[&str], cap: usize) -> Self {
        let mut c = ClusterOrder::default();
        for g in gateways {
            c.set_listening(g, true);
            c.heartbeat(g, H, 1_000, 60_000);
        }
        let config = OrderConfig {
            cap,
            model_cap: cap,
            floor: 1,
            global_cap: 100,
            global_share: 100,
        };
        let mut scene = Scene {
            c,
            now: 1_000,
            config,
            last: 0,
        };
        for g in gateways {
            scene.report(g, 1, &[]).unwrap();
        }
        scene
    }

    fn report(&mut self, g: &str, epoch: u64, holdings: &[PoolHoldings]) -> OrderAnswer {
        let answer = self.c.reconcile(&by(g, epoch), self.now, holdings, false);
        self.c.check();
        answer
    }

    /// A request of the one key of `tenant`, whose group has its number.
    fn waiter(&mut self, tenant: u64) -> OrderWaiter {
        self.last += 1;
        OrderWaiter {
            id: self.last,
            line: 0,
            age_ms: 0,
            cost: 100.0,
            slots: 1,
            group: format!("g{tenant}"),
            group_weight: 100,
            tenant: id(tenant),
            tenant_weight: 100,
            tenant_cap: 0,
            key: id(tenant * 10),
            key_weight: 100,
            key_cap: 0,
            hold: None,
        }
    }

    fn arrive_as(&mut self, g: &str, pool: &str, w: OrderWaiter) -> OrderReply {
        let config = self.config.clone();
        let answer = self.c.arrive(&by(g, 1), self.now, pool, &config, &[w]);
        self.c.check();
        answer.unwrap()
    }

    fn arrive(&mut self, g: &str, tenant: u64) -> OrderReply {
        let w = self.waiter(tenant);
        self.arrive_as(g, POOL, w)
    }

    fn release(&mut self, g: &str, r: &OrderRelease) -> OrderReply {
        let answer = self.c.release(&by(g, 1), self.now, r);
        self.c.check();
        answer.unwrap()
    }

    /// It ran as long as others do.
    fn end(&mut self, g: &str, grant: &OrderGrant) -> OrderReply {
        let (held_ms, cost) = (100.0, grant.charged.cost);
        self.release(g, &back(grant, OrderEnd::Settle { held_ms, cost }))
    }

    fn pokes(&mut self) -> Vec<String> {
        self.c.take_pokes().into_iter().map(|(g, _)| g).collect()
    }

    fn poll(&mut self, g: &str) -> OrderReply {
        let answer = self.c.poll(&by(g, 1), self.now, &[], &[], 0, &[]);
        self.c.check();
        answer.unwrap()
    }

    fn running(&self, pool: &str) -> usize {
        self.c.counts.total(&pool_field(pool))
    }

    fn standing(&self, tenant: u64) -> f64 {
        let order = &self.c.pools[POOL].order;
        order.tenant_at(order.tenant(&id(tenant)).unwrap())
    }
}

fn by(gateway: &str, epoch: u64) -> OrderCaller {
    OrderCaller {
        gateway: gateway.into(),
        algorithm: H,
        epoch,
    }
}

fn ids(reply: &OrderReply) -> Vec<u64> {
    reply.grants.iter().map(|g| g.id).collect()
}

fn holding(n: usize, tenant: u64) -> PoolHoldings {
    PoolHoldings {
        pool: POOL.into(),
        in_flight: n,
        slots: n,
        tenants: vec![(id(tenant), n)],
        keys: vec![(id(tenant * 10), n)],
    }
}

fn session(id: &str, arrived_ago: u64) -> SlotHold {
    SlotHold {
        id: id.into(),
        ttl: std::time::Duration::from_millis(200),
        max_held: 1,
        arrived_ago: std::time::Duration::from_millis(arrived_ago),
        remember: std::time::Duration::from_secs(60),
        max_run: 2,
    }
}

#[test]
fn a_freed_slot_goes_to_whoever_waits_wherever_that_is() {
    let mut s = Scene::new(&["a", "b"], 1);
    let first = s.arrive("a", 1).grants.remove(0);
    assert!(s.arrive("a", 1).grants.is_empty());
    assert!(s.arrive("b", 2).grants.is_empty());
    // The tenant that has had nothing goes next, on the other gateway.
    let reply = s.end("a", &first);
    assert!(reply.grants.is_empty());
    assert_eq!(s.pokes(), ["b"]);
    assert_eq!(s.running(POOL), 1, "the slot on offer counts");
    let second = s.poll("b").grants.remove(0);
    assert_eq!((second.id, second.tenant), (3, id(2)));
    // The next one is on the gateway that ends it: no second trip.
    let reply = s.end("b", &second);
    assert!(reply.grants.is_empty() && s.pokes() == ["a"]);
    assert_eq!(ids(&s.poll("a")), [2]);
}

#[test]
fn an_offer_nobody_collects_is_undone_with_everything_of_its_gateway() {
    let mut s = Scene::new(&["a", "b"], 1);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.arrive("b", 2);
    s.arrive("a", 1);
    let before = s.standing(2);
    s.end("a", &first);
    assert!(s.standing(2) > before, "an offer is billed");
    s.now += OFFER_MS - 1;
    assert!(s.poll("a").grants.is_empty(), "it stands so long");
    s.now += 1;
    // Any call takes it back; b's other request does not count any more.
    let reply = s.poll("a");
    assert_eq!(ids(&reply), [4]);
    assert_eq!(s.c.pools[POOL].order.waiting(), 0);
    let line = reply.line;
    let told = s.poll("b");
    assert!(
        told.grants.is_empty() && told.line > line,
        "b gets a new line"
    );
    // It brings its request again, as old as it is.
    let mut again = s.waiter(2);
    (again.id, again.age_ms, again.line) = (3, 300, line);
    s.arrive_as("b", POOL, again);
    assert_eq!(s.standing(2), before, "nothing was billed for the lapse");
    assert_eq!(s.c.pools[POOL].order.waiting(), 1);
}

#[test]
fn a_gateway_that_lets_offers_lapse_waits_longer_each_time() {
    let mut s = Scene::new(&["a", "b"], 1);
    let mut mutes = Vec::new();
    for _ in 0..6 {
        let running = s.arrive("a", 1).grants.remove(0);
        s.arrive("b", 2);
        s.end("a", &running);
        s.now += OFFER_MS;
        s.poll("a");
        mutes.push(s.poll("b").mute_ms);
    }
    assert_eq!(mutes, [0, 500, 1_000, 2_000, 4_000, 4_000]);
    // One it collects ends that.
    let running = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.end("a", &running);
    let collected = s.poll("b").grants.remove(0);
    s.end("b", &collected);
    let running = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.end("a", &running);
    s.now += OFFER_MS;
    s.poll("a");
    assert_eq!(s.c.lines["b"].strikes, 1);
}

#[test]
fn a_clock_that_goes_back_keeps_nobody_waiting() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.now += 30_000;
    for _ in 0..2 {
        let running = s.arrive("a", 1).grants.remove(0);
        s.arrive("b", 2);
        s.end("a", &running);
        s.now += OFFER_MS;
        s.poll("a");
    }
    assert_eq!(s.poll("b").mute_ms, 500);
    s.now -= 20_000;
    assert_eq!(s.poll("b").mute_ms, 0);
}

/// Or its requests would seem to stand in the line that is gone.
#[test]
fn a_backend_that_lost_everything_names_no_line_as_before() {
    let mut s = Scene::new(&["a"], 1);
    let first = s.arrive("a", 1).grants.remove(0);
    let before = s.arrive("a", 1).line;
    s.now += 1;
    s.c = ClusterOrder::default();
    s.c.heartbeat("a", H, s.now, 60_000);
    let after = s.report("a", 2, &[holding(1, 1)]).unwrap().line;
    assert!(after > before, "{after} after {before}");
    drop(first);
}

#[test]
fn a_gateway_nobody_can_reach_is_passed_over_and_one_that_polls_is_not() {
    for (silent_for, served) in [(SEEN_MS, true), (SEEN_MS + 1, false)] {
        let mut s = Scene::new(&["a", "b"], 1);
        s.c.set_listening("b", false);
        let first = s.arrive("a", 1).grants.remove(0);
        s.arrive("b", 2);
        s.arrive("a", 1);
        s.now += silent_for;
        let reply = s.end("a", &first);
        assert_eq!(reply.grants.is_empty(), served);
        if served {
            assert_eq!(ids(&s.poll("b")), [2]);
        } else {
            assert_eq!(s.poll("b").mute_ms, 0, "that was no lapse");
        }
    }
}

#[test]
fn a_request_that_changes_lines_keeps_its_place_if_that_is_known() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.arrive("a", 1);
    for _ in 0..SWEEP_PER_CALL + 2 {
        s.arrive("b", 2);
    }
    let old = s.poll("b").line;
    s.now += 50;
    // Nobody is served, so nothing but the sweep of this call drops places.
    let mut call = Call::new(None, s.now, 0);
    s.c.void("b", false, &mut call);
    s.c.check();
    let place = |s: &Scene, line: u64, id: u64| {
        let waits = s.c.waits.get(&("b".to_string(), line));
        waits.and_then(|w| w.get(&id)).map(|w| w.place)
    };
    let last = s.last;
    let was = place(&s, old, last).unwrap();
    let mut again = s.waiter(2);
    (again.id, again.line) = (last, old);
    let line = s.arrive_as("b", POOL, again.clone()).line;
    assert_eq!(place(&s, line, last), Some(was));
    // Sent again: it is in line already.
    s.arrive_as("b", POOL, again);
    assert_eq!(place(&s, line, last), Some(was));
    // One that has been swept lines up again by its age.
    let mut swept = s.waiter(2);
    (swept.id, swept.line, swept.age_ms) = (2, old, 50);
    s.arrive_as("b", POOL, swept);
    let at = place(&s, line, 2).unwrap();
    assert!(at.arrival == was.arrival && at.id > was.id);
}

#[test]
fn a_report_raises_the_epoch_and_cancels_offers() {
    let mut s = Scene::new(&["a", "b"], 2);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("a", 1);
    s.arrive("b", 2);
    s.end("a", &first);
    assert_eq!(s.running(POOL), 2, "b has an offer");
    assert_eq!(s.report("b", 1, &[]), Err(OrderRefusal::StartOver));
    let reply = s.report("b", 2, &[holding(1, 2)]).unwrap();
    assert!(
        reply.grants.is_empty(),
        "offers are not collected by a report"
    );
    assert_eq!(s.c.counts.held("b", &pool_field(POOL)), 1);
    assert_eq!(s.running(POOL), 2);
    // Calls of the old epoch come too late, the report's too.
    let late = s.c.poll(&by("b", 1), s.now, &[], &[], 0, &[]);
    assert_eq!(late, Err(OrderRefusal::StartOver));
    assert_eq!(s.report("b", 2, &[]), Err(OrderRefusal::StartOver));
    assert_eq!(s.running(POOL), 2);
}

#[test]
fn what_a_report_no_longer_names_is_free_for_others() {
    let mut s = Scene::new(&["a", "b"], 2);
    s.report("a", 2, &[holding(2, 1)]).unwrap();
    s.arrive("b", 2);
    let reply = s.report("a", 3, &[holding(1, 1)]).unwrap();
    assert!(reply.grants.is_empty());
    assert_eq!(ids(&s.poll("b")), [1]);
}

#[test]
fn a_dead_gateways_slots_and_places_go_to_the_others() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.arrive("a", 1);
    s.arrive("a", 1);
    s.arrive("b", 2);
    s.now += 59_000;
    s.c.heartbeat("b", H, s.now, 60_000);
    assert!(s.poll("b").grants.is_empty());
    s.now += 1_000;
    let live = s.c.heartbeat("b", H, s.now, 60_000);
    assert_eq!((live.live, live.ordered), (1, true));
    s.c.check();
    assert_eq!(ids(&s.poll("b")), [3]);
    // It is not live, and once it is it has to report before anything else.
    let call = |s: &mut Scene| s.c.poll(&by("a", 1), s.now, &[], &[], 0, &[]);
    assert_eq!(call(&mut s), Err(OrderRefusal::NotLive));
    s.c.heartbeat("a", H, s.now, 60_000);
    assert_eq!(call(&mut s), Err(OrderRefusal::StartOver));
}

#[test]
fn deregistering_does_what_an_expired_heartbeat_would() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.arrive("a", 1);
    s.arrive("b", 2);
    s.c.deregister("a", H, s.now);
    s.c.check();
    assert_eq!(ids(&s.poll("b")), [2]);
    assert!(!s.c.replicas.contains_key("a") && !s.c.lines.contains_key("a"));
}

#[test]
fn an_old_gateway_stops_the_order_and_its_end_starts_a_new_one() {
    let mut s = Scene::new(&["a", "b"], 1);
    let running = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.end("a", &running);
    s.c.old_heartbeat("old", s.now, 1_000);
    let refused = s.c.poll(&by("b", 1), s.now, &[], &[], 0, &[]);
    assert_eq!(refused, Err(OrderRefusal::OldGateway));
    let refused = s.report("b", 2, &[]);
    assert_eq!(refused, Err(OrderRefusal::OldGateway));
    assert!(!s.c.heartbeat("b", H, s.now, 60_000).ordered);
    // The offer is an ordinary held slot to it, which it frees in time.
    s.now += OFFER_MS;
    s.c.old_heartbeat("old", s.now, 1_000);
    assert_eq!(s.running(POOL), 0);
    s.now += 1_000;
    assert!(s.c.heartbeat("b", H, s.now, 60_000).ordered);
    let refused = s.c.poll(&by("b", 1), s.now, &[], &[], 0, &[]);
    assert_eq!(refused, Err(OrderRefusal::StartOver), "everyone reports");
    assert!(s.c.pools.is_empty() && s.c.waits.is_empty() && s.c.offers.is_empty());
    s.report("b", 1, &[]).unwrap();
}

#[test]
fn gateways_that_disagree_on_the_algorithm_share_no_order() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.c.deregister("b", H, s.now);
    assert!(!s.c.heartbeat("b", W, s.now, 60_000).ordered);
    let refused = s.c.poll(&by("a", 1), s.now, &[], &[], 0, &[]);
    assert_eq!(refused, Err(OrderRefusal::OldGateway));
    s.c.deregister("a", H, s.now);
    assert!(s.c.heartbeat("b", W, s.now, 60_000).ordered);
    let caller = OrderCaller {
        algorithm: W,
        ..by("b", 1)
    };
    s.c.reconcile(&caller, s.now, &[], false).unwrap();
}

#[test]
fn the_last_gateway_takes_the_order_with_it() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.arrive("a", 1);
    s.arrive("a", 1);
    let sole = |s: &mut Scene, epoch| {
        let holdings = [holding(1, 1)];
        s.c.reconcile(&by("a", epoch), s.now, &holdings, true)
            .unwrap()
    };
    assert!(sole(&mut s, 2).line > 0, "another one is live");
    s.c.deregister("b", H, s.now);
    assert_eq!(sole(&mut s, 3).line, 0);
    assert!(s.c.pools.is_empty() && s.c.lines.is_empty());
    assert_eq!(s.running(POOL), 1, "what it runs still counts");
}

#[test]
fn a_grant_nobody_had_use_for_costs_nothing() {
    let mut s = Scene::new(&["a", "b"], 1);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.arrive("b", 3);
    s.end("a", &first);
    let unused = s.poll("b").grants.remove(0);
    let billed = s.standing(2);
    assert_eq!(ids(&s.release("b", &back(&unused, OrderEnd::Undo))), [3]);
    assert!(s.c.pools[POOL].order.tenant(&id(2)).is_none(), "{billed}");
}

#[test]
fn callers_that_go_leave_the_line_or_give_their_offer_back() {
    let mut s = Scene::new(&["a", "b"], 1);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.arrive("b", 2);
    s.arrive("a", 1);
    s.c.leave(&by("b", 1), s.now, &[2]).unwrap();
    s.c.check();
    s.end("a", &first);
    // The offer is for the one left; its caller goes too.
    let reply = s.c.leave(&by("b", 1), s.now, &[3, 77]).unwrap();
    s.c.check();
    assert!(reply.grants.is_empty());
    assert_eq!(ids(&s.poll("a")), [4]);
}

#[test]
fn a_bill_ends_as_slot_time_at_the_going_rate() {
    let mut s = Scene::new(&["a"], 2);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("a", 2);
    s.arrive("a", 3);
    // 100 for 100 ms sets the rate at 1 a ms.
    s.end("a", &first);
    let long = s.c.pools[POOL].order.keys.len();
    assert!(long >= 2);
    let mut w = s.waiter(3);
    w.cost = 100.0;
    s.arrive_as("a", POOL, w);
    let grant = OrderGrant {
        id: 0,
        ..first.clone()
    };
    // A bill of another ledger is made in full where the key stands now.
    s.arrive("a", 1);
    let before = s.standing(1);
    let mut other = back(
        &grant,
        OrderEnd::Settle {
            held_ms: 300.0,
            cost: 100.0,
        },
    );
    other.charged.ledger += 1;
    s.release("a", &other);
    let rate = 199.5 / (99.5 + 300.0);
    let by = s.standing(1) - before;
    assert!((by - 300.0 * rate / 100.0).abs() < 1e-9, "{by}");
}

#[test]
fn a_sessions_slot_is_held_and_goes_to_its_next_step() {
    let mut s = Scene::new(&["a", "b"], 1);
    let step = |s: &mut Scene, g: &str, ago: u64| {
        let mut w = s.waiter(1);
        (w.hold, w.age_ms) = (Some("m:m|s".into()), ago);
        s.arrive_as(g, POOL, w)
    };
    let end = |s: &mut Scene, g: &str, grant: &OrderGrant, ran: u64| {
        let end = OrderEnd::Settle {
            held_ms: ran as f64,
            cost: 100.0,
        };
        let mut r = back(grant, end);
        r.hold = Some(session("m:m|s", ran));
        s.release(g, &r)
    };
    let first = step(&mut s, "a", 0).grants.remove(0);
    s.arrive("b", 2);
    s.now += 10;
    // The first step follows on from nothing: its slot is free.
    end(&mut s, "a", &first, 10);
    let other = s.poll("b").grants.remove(0);
    s.now += 10;
    step(&mut s, "a", 0);
    s.end("b", &other);
    let second = s.poll("a").grants.remove(0);
    s.arrive("b", 2);
    s.now += 5;
    // The second does. Its slot is held although another tenant waits.
    assert!(end(&mut s, "a", &second, 5).grants.is_empty());
    assert_eq!(s.c.counts.total(&held_field(POOL)), 1);
    assert_eq!(s.running(POOL), 1);
    // The next step takes it on whichever gateway it comes to.
    let third = step(&mut s, "b", 0).grants.remove(0);
    assert_eq!(s.c.counts.total(&held_field(POOL)), 0);
    // If that waits already, the slot goes straight to it (R9), and after
    // `max_run` holds in a row to who has waited meanwhile.
    step(&mut s, "a", 0);
    s.now += 5;
    assert!(end(&mut s, "b", &third, 5).grants.is_empty());
    let fourth = s.poll("a").grants.remove(0);
    assert_eq!(fourth.tenant, id(1));
    s.now += 5;
    end(&mut s, "a", &fourth, 5);
    assert_eq!(s.poll("b").grants.remove(0).tenant, id(2));
}

#[test]
fn a_held_slot_runs_out_or_gives_way() {
    for starving in [false, true] {
        let mut s = Scene::new(&["a", "b"], 1);
        let mut grant = s.arrive("a", 1).grants.remove(0);
        for _ in 0..2 {
            let mut r = back(&grant, OrderEnd::Pardon { held_ms: 5.0 });
            r.hold = Some(session("m:m|s", 0));
            s.release("a", &r);
            if s.c.holds.is_empty() {
                grant = s.arrive("a", 1).grants.remove(0);
            }
        }
        assert_eq!(s.c.holds.len(), 1);
        s.arrive("b", 2);
        if starving {
            let pools = [POOL.to_string()];
            let answer = s.c.poll(&by("b", 1), s.now, &[], &pools, 1_000, &[]);
            assert_eq!(answer.unwrap().grants.len(), 1);
        } else {
            s.now += 199;
            assert!(s.poll("b").grants.is_empty());
            s.now += 1;
            assert_eq!(s.poll("b").grants.len(), 1);
        }
        s.c.check();
    }
}

/// Interactive work goes first, and background work moves within its floor.
#[test]
fn background_work_yields_but_for_its_floor() {
    let mut s = Scene::new(&["a"], 4);
    let batch = "b:m";
    s.config.cap = 2;
    let arrive = |s: &mut Scene, slots: usize| {
        let mut w = s.waiter(9);
        w.slots = slots;
        s.arrive_as("a", batch, w)
    };
    let first = arrive(&mut s, 1).grants.remove(0);
    let second = arrive(&mut s, 1).grants.remove(0);
    assert!(arrive(&mut s, 1).grants.is_empty(), "its share is two");
    s.config.cap = 4;
    let one = s.arrive("a", 1).grants.remove(0);
    s.arrive("a", 1);
    assert!(s.arrive("a", 1).grants.is_empty(), "the model is full");
    // Background work holds more than its floor, so the next slot it frees
    // goes to the interactive one.
    s.end("a", &first);
    assert_eq!((s.running(POOL), s.running(batch)), (3, 1));
    s.arrive("a", 1);
    // Below it, a slot is its own even while others wait.
    let reply = s.end("a", &second);
    assert_eq!(reply.grants[0].pool, batch);
    // Nor does an interactive one take the last slot from its floor.
    s.end("a", &one);
    assert_eq!((s.running(POOL), s.running(batch)), (3, 1));
}

/// The slot kept for the floor goes to interactive work in the same call
/// when the background request that was to have it turns out to be gone.
#[test]
fn a_floor_is_not_kept_for_a_gateway_that_is_gone() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.c.set_listening("b", false);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("a", 1);
    let w = s.waiter(9);
    s.arrive_as("b", "b:m", w);
    s.now += SEEN_MS + 1;
    assert_eq!(ids(&s.end("a", &first)), [2]);
}

/// Work of other models holds background work back; when it ends, the call
/// that ends it serves who waited for that.
#[test]
fn background_work_goes_on_when_other_models_leave_room() {
    let mut s = Scene::new(&["a"], 4);
    (s.config.global_share, s.config.floor) = (2, 0);
    let mut running = Vec::new();
    for pool in ["m:x", "m:y", "b:m", "b:m"] {
        let w = s.waiter(1);
        running.extend(s.arrive_as("a", pool, w).grants);
    }
    assert_eq!(running.len(), 2);
    assert_eq!(ids(&s.end("a", &running[0])), [3]);
    assert_eq!(ids(&s.end("a", &running[1])), [4]);
}

/// A heartbeat does not hold the others up for long however many pools and
/// quiet tenants there are: they take turns.
#[test]
fn heartbeats_look_after_the_pools_in_turn() {
    let mut s = Scene::new(&["a"], 1_000);
    let quiet = |s: &Scene, n: usize| s.c.pools[&format!("m:{n:03}")].order.quiet.len();
    // In each pool one runs, and the others are done and ahead of it.
    let fill = |s: &mut Scene, n: usize, tenants: u64| {
        let pool = format!("m:{n:03}");
        for tenant in 0..=tenants {
            let mut w = s.waiter(tenant);
            w.group = "g".into();
            let grant = s.arrive_as("a", &pool, w).grants.remove(0);
            if tenant > 0 {
                s.end("a", &grant);
            }
        }
    };
    s.c.heartbeat("a", H, s.now, 60_000);
    for n in 0..POOLS_PER_BEAT + 3 {
        fill(&mut s, n, 1);
    }
    s.c.heartbeat("a", H, s.now, 60_000);
    assert_eq!(s.c.beat_at, format!("m:{:03}", POOLS_PER_BEAT - 1));
    s.c.heartbeat("a", H, s.now, 60_000);
    assert_eq!(s.c.beat_at, format!("m:{:03}", POOLS_PER_BEAT - 4));
    let mut s = Scene::new(&["a"], 1_000);
    for n in 0..3 {
        fill(&mut s, n, 300);
        assert_eq!(quiet(&s, n), 300);
    }
    for at in ["m:000", "m:001", "m:002", "m:000"] {
        s.c.heartbeat("a", H, s.now, 60_000);
        assert_eq!(s.c.beat_at, at);
    }
}

/// A request of several slots waits for all of them, or runs alone.
#[test]
fn a_big_background_request_waits_for_its_slots() {
    let mut s = Scene::new(&["a"], 4);
    let batch = "b:m";
    let arrive = |s: &mut Scene, slots: usize| {
        let mut w = s.waiter(9);
        w.slots = slots;
        s.arrive_as("a", batch, w)
    };
    let small = arrive(&mut s, 2).grants.remove(0);
    assert!(arrive(&mut s, 3).grants.is_empty());
    assert!(arrive(&mut s, 1).grants.is_empty(), "nobody goes past it");
    assert_eq!(s.end("a", &small).grants.len(), 2);
    assert_eq!(s.running(batch), 4);
    let mut s = Scene::new(&["a"], 4);
    assert_eq!(arrive(&mut s, 9).grants.len(), 1, "alone it may");
}

#[test]
fn pools_take_turns_at_the_global_ceiling() {
    let mut s = Scene::new(&["a"], 10);
    s.config.global_cap = 2;
    let mut running = Vec::new();
    for pool in ["m:x", "m:x", "m:x", "m:x", "m:y", "m:y", "b:z", "b:z"] {
        let w = s.waiter(1);
        running.extend(s.arrive_as("a", pool, w).grants);
    }
    assert_eq!(running.len(), 2);
    let mut served = Vec::new();
    while let Some(grant) = running.pop() {
        let reply = s.end("a", &grant);
        assert!(s.c.counts.total(GLOBAL_FIELD) <= 2);
        served.extend(reply.grants.iter().map(|g| g.pool.clone()));
        running.extend(reply.grants);
    }
    assert_eq!(served, ["m:x", "m:y", "m:x", "m:y", "b:z", "b:z"]);
    assert!(s.c.is_drained());
}

#[test]
fn one_call_gives_so_many_slots_and_asks_for_another() {
    let mut s = Scene::new(&["a"], 100);
    s.report("a", 2, &[holding(100, 1)]).unwrap();
    let mut waiters: Vec<OrderWaiter> = (0..40).map(|_| s.waiter(2)).collect();
    for w in &mut waiters {
        w.group = "g".into();
    }
    let config = s.config.clone();
    let caller = by("a", 2);
    s.c.arrive(&caller, s.now, POOL, &config, &waiters).unwrap();
    let reply = s.report("a", 3, &[]).unwrap();
    assert!(
        reply.more && reply.grants.is_empty(),
        "its line went with it, though it takes calls to clear it away"
    );
    s.report("a", 4, &[holding(100, 1)]).unwrap();
    let caller = by("a", 4);
    s.c.arrive(&caller, s.now, POOL, &config, &waiters).unwrap();
    let raised = OrderConfig {
        cap: 200,
        global_cap: 200,
        ..config
    };
    let configs = [(POOL.to_string(), raised)];
    let mut got = Vec::new();
    let mut reply = s.c.poll(&caller, s.now, &configs, &[], 0, &[]).unwrap();
    loop {
        s.c.check();
        got.push(reply.grants.len());
        if !reply.more {
            break;
        }
        reply = s.c.poll(&caller, s.now, &[], &[], 0, &[]).unwrap();
    }
    assert_eq!(got, [GRANTS_PER_CALL; 5]);
}

#[test]
fn the_first_seed_of_a_ledger_sets_who_is_ahead() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.report("a", 2, &[holding(1, 1)]).unwrap();
    s.arrive("b", 2);
    let seed = OrderSeed {
        groups: vec![
            SeedGroup::of("g1", 5.0),
            SeedGroup::of("g2", 0.0),
            SeedGroup::of("g3", 2.0),
        ],
        tenants: vec![
            SeedTenant::of(1, 0.0),
            SeedTenant::of(2, 1.0),
            SeedTenant::of(3, 4.0),
        ],
        keys: vec![SeedKey::of(1, 3.0), SeedKey::of(3, 0.5)],
    };
    let config = s.config.clone();
    let reply = s.c.seed(&by("a", 2), s.now, POOL, &config, &seed);
    s.c.check();
    let (ledger, taken) = reply.unwrap().seeded.unwrap();
    assert!(taken && ledger == s.c.pools[POOL].order.ledger());
    let order = &s.c.pools[POOL].order;
    let at = |g: &str| order.groups[g].v;
    assert_eq!((at("g1"), at("g2"), at("g3")), (5.0, 0.0, 2.0));
    assert_eq!(order.keys[&id(10)].v, 3.0);
    assert_eq!(order.keys[&id(10)].running, 1, "what runs is known");
    assert!(order.tenant(&id(3)).is_none(), "nobody to be ahead of");
    // Who comes second is told, and changes nothing.
    let more = OrderSeed {
        groups: vec![SeedGroup::of("g2", 99.0)],
        ..OrderSeed::default()
    };
    let config = s.config.clone();
    let reply = s.c.seed(&by("b", 1), s.now, POOL, &config, &more);
    assert_eq!(reply.unwrap().seeded, Some((ledger, false)));
    assert_eq!(s.c.pools[POOL].order.groups["g2"].v, 0.0);
}

impl SeedGroup {
    fn of(name: &str, lead: f64) -> Self {
        SeedGroup {
            name: name.into(),
            weight: 100,
            lead,
        }
    }
}
impl SeedTenant {
    fn of(tenant: u64, lead: f64) -> Self {
        SeedTenant {
            id: id(tenant),
            group: format!("g{tenant}"),
            weight: 100,
            cap: 0,
            lead,
        }
    }
}
impl SeedKey {
    fn of(tenant: u64, lead: f64) -> Self {
        SeedKey {
            id: id(tenant * 10),
            tenant: id(tenant),
            weight: 100,
            cap: 0,
            lead,
        }
    }
}

#[test]
fn usage_tells_of_those_asked_for() {
    let mut s = Scene::new(&["a"], 2);
    s.arrive("a", 1);
    s.arrive("a", 1);
    s.arrive("a", 2);
    let asked = s.c.usage(s.now, POOL, &[id(1), id(7)], &[id(10), id(20)]);
    assert_eq!(asked.ledger, s.c.pools[POOL].order.ledger());
    let names: Vec<&str> = asked.groups.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["g1"]);
    let t = &asked.tenants[0];
    assert_eq!((t.standing, t.waiting, t.running), (2.0, 0, 2));
    assert_eq!(asked.keys.len(), 2);
    assert_eq!(s.c.usage(s.now, "m:other", &[id(1)], &[]).ledger, 0);
}

/// Requests that a gateway ran before the order knew of them count against
/// the caps of who comes later.
#[test]
fn what_ran_before_counts_for_a_tenant_the_order_meets_later() {
    let mut s = Scene::new(&["a", "b"], 10);
    s.report("a", 2, &[holding(2, 1)]).unwrap();
    let mut w = s.waiter(1);
    w.tenant_cap = 2;
    assert!(s.arrive_as("b", POOL, w).grants.is_empty());
    assert!(s.report("a", 3, &[holding(1, 1)]).is_ok());
    assert_eq!(s.poll("b").grants.len(), 1);
}

/// Gateways do not begin with the order at the same moment, nor leave it: what
/// one claims meanwhile counts against a cap at once, and what it gives back
/// no longer does.
#[test]
fn a_cap_holds_with_a_gateway_that_claims_beside_the_order() {
    let mut s = Scene::new(&["a"], 10);
    s.c.heartbeat("b", H, s.now, 60_000);
    let capped = |s: &mut Scene| {
        let mut w = s.waiter(1);
        w.tenant_cap = 2;
        s.arrive_as("a", POOL, w).grants.len()
    };
    let who = [id(1), id(10)];
    assert_eq!(capped(&mut s), 1);
    assert!(s.c.claim("b", s.now, POOL, who, 1));
    assert_eq!(capped(&mut s), 0, "two run");
    s.c.unclaim("b", POOL, who, 1);
    assert_eq!(s.poll("a").grants.len(), 1, "one runs");
    assert_eq!(s.running(POOL), 2);
}

/// Its slot would be free for others while the gateway may still collect it.
#[test]
fn an_offer_that_ran_out_is_not_freed_by_a_gateway_that_claims() {
    let mut s = Scene::new(&["a", "b"], 1);
    s.c.heartbeat("c", H, s.now, 60_000);
    let first = s.arrive("a", 1).grants.remove(0);
    s.arrive("b", 2);
    s.end("a", &first);
    s.now += OFFER_MS;
    assert!(s.c.claim("c", s.now, "another", [id(3), id(30)], 1));
    assert_eq!(s.running(POOL), 1);
    assert!(s.poll("b").grants.is_empty(), "it is taken back");
    assert_eq!(s.running(POOL), 0);
}
