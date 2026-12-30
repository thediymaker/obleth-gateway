//! Whether the cluster's order asks more than the backend can do. It has all
//! calls of all replicas run one after the other, so when requests are short
//! and many, slots stand empty while the calls that give them back queue.
//! Claims cost it less: each replica then decides by its own queues again for
//! the models with most of the requests, and what that is short of in fairness
//! is less than what the slots lose.
//!
//! What this replica sees of it is how long its own calls take, for whatever
//! reason. It counts as too much when, a second long, both of these hold:
//! there was mostly something to say that had to wait for calls under way,
//! and slots given back stood empty for a good part of the time they had been
//! in use. A model with long requests has so much slot time that what short
//! ones beside it lose would not show, so each pool is also looked at by
//! itself. More has to be lost then, since it is not lost by most.
//! How long the quickest call took does not count, since that is the
//! way there and back, and claims take it too. Long requests lose little by
//! waiting for a call, and few short ones do not wait: neither is too much.

use std::collections::HashMap;
use std::time::Duration;

use super::{Instant, PoolKey};

/// It is looked at once in so long, and has to be too much so often in a row.
const WINDOW: Duration = Duration::from_millis(500);
const WINDOWS: u32 = 2;
/// The part of the time that something had to wait to be said times the part of
/// slot time lost from which on it is too much, and the least of each.
const TOO_MUCH: f64 = 0.04;
/// The same for one pool among others: some 350 requests of 40 ms a second
/// beside 256 long ones come to 0.02 to 0.055, three times as many, which
/// Redis cannot keep up with, to 0.17 and more.
const TOO_MUCH_OF_ONE: f64 = 0.1;
const HELD_UP: f64 = 0.15;
const LOST: f64 = 0.08;
/// Fewer requests of a pool than this in a window say nothing.
const LEAST: usize = 10;

/// Slot time of a pool that was used and that was lost, in ms, and how many
/// requests that was of.
#[derive(Default)]
struct Given {
    used: f64,
    lost: f64,
    ended: usize,
}

pub(super) struct Strain {
    /// Since when this window runs, and since when something has had to wait.
    since: Instant,
    held_up_since: Option<Instant>,
    held_up: Duration,
    given: HashMap<PoolKey, Given>,
    /// Windows in a row that were too much.
    strained: u32,
    /// The quickest call since the order decides here, and how long they take
    /// of late, in ms.
    quickest: f64,
    usual: f64,
}

impl Strain {
    pub(super) fn new(now: Instant) -> Self {
        Strain {
            since: now,
            held_up_since: None,
            held_up: Duration::ZERO,
            given: HashMap::new(),
            strained: 0,
            quickest: f64::MAX,
            usual: 0.0,
        }
    }

    /// Whether something waits to be said now while calls are under way.
    pub(super) fn holds_up(&mut self, now: Instant, waits: bool) {
        match (self.held_up_since, waits) {
            (None, true) => self.held_up_since = Some(now),
            (Some(since), false) => {
                self.held_up += now.saturating_duration_since(since);
                self.held_up_since = None;
            }
            _ => {}
        }
    }

    /// A call was answered after so long.
    pub(super) fn answered(&mut self, after: Duration) {
        let ms = after.as_secs_f64() * 1e3;
        self.quickest = self.quickest.min(ms);
        self.usual += (ms - self.usual) / 8.0;
    }

    /// How long calls take of late.
    pub(super) fn usual(&self) -> Duration {
        Duration::from_secs_f64(self.usual / 1e3)
    }

    /// Begin anew, but for what is known of the way there.
    pub(super) fn restart(&mut self, now: Instant) {
        (self.since, self.held_up, self.held_up_since) = (now, Duration::ZERO, None);
        self.given.clear();
        self.strained = 0;
    }

    /// A request that ran for `ran` ms in so many slots of `pool` ended so
    /// long ago, and the backend knows now.
    pub(super) fn given_back(&mut self, pool: PoolKey, ran: f64, slots: usize, ago: Duration) {
        let late = (ago.as_secs_f64() * 1e3 - self.quickest).max(0.0);
        let given = self.given.entry(pool).or_default();
        given.used += ran * slots as f64;
        given.lost += late * slots as f64;
        given.ended += 1;
    }

    /// Once a window is over, if it has been too much: the models with the most
    /// requests, that make up half of all, and how many of each ended in a
    /// second. It is their number that costs the backend its time, whichever
    /// model has the slots that stand empty. If it is still too much without
    /// them, the next ones follow.
    pub(super) fn too_much(&mut self, now: Instant) -> Option<Vec<(PoolKey, f64)>> {
        let took = now.saturating_duration_since(self.since);
        if took < WINDOW {
            return None;
        }
        let waits = self.held_up_since.is_some();
        self.holds_up(now, false);
        let took = took.as_secs_f64();
        let held_up = self.held_up.as_secs_f64() / took;
        let all = self.given.values().fold(Given::default(), |all, of| Given {
            used: all.used + of.used,
            lost: all.lost + of.lost,
            ended: all.ended + of.ended,
        });
        let hurts = |of: &Given, too_much: f64| {
            let lost = of.lost / (of.lost + of.used).max(f64::MIN_POSITIVE);
            of.ended >= LEAST && lost >= LOST && held_up * lost >= too_much
        };
        let one = self.given.values().any(|of| hurts(of, TOO_MUCH_OF_ONE));
        // Not one that began long before anything happened.
        let counts = took < 4.0 * WINDOW.as_secs_f64();
        let strained = counts && held_up >= HELD_UP && (hurts(&all, TOO_MUCH) || one);
        let given = std::mem::take(&mut self.given);
        self.strained = if strained { self.strained + 1 } else { 0 };
        (self.since, self.held_up) = (now, Duration::ZERO);
        self.holds_up(now, waits);
        (self.strained >= WINDOWS).then(|| most_of(given, all.ended, took))
    }
}

/// The models that have half of all `ended` requests, those with the most
/// first: by their interactive pools, and how many ended in a second.
fn most_of(given: HashMap<PoolKey, Given>, ended: usize, took: f64) -> Vec<(PoolKey, f64)> {
    let mut models: HashMap<PoolKey, usize> = HashMap::new();
    for (pool, of) in given {
        let model = match pool {
            PoolKey::Background(model) => PoolKey::Model(model),
            pool => pool,
        };
        *models.entry(model).or_default() += of.ended;
    }
    let mut models: Vec<(PoolKey, usize)> = models.into_iter().collect();
    models.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.slot_id().cmp(&b.0.slot_id()))
    });
    let mut some = 0;
    models
        .into_iter()
        .take_while(|(_, n)| {
            let more = 2 * some < ended;
            some += n;
            more
        })
        .map(|(model, n)| (model, n as f64 / took))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: f64) -> Duration {
        Duration::from_secs_f64(ms / 1e3)
    }

    fn pool(name: &str) -> PoolKey {
        PoolKey::Model(name.into())
    }

    /// Windows in which requests of `ran` ms end, so many in each, that wait
    /// `late` ms to be given back, with something to say for that part of the
    /// time. When it is too much, and how many end in a second then.
    fn found(windows: usize, n: usize, ran: f64, late: f64, waits: f64) -> Option<(usize, f64)> {
        let mut now = Instant::now();
        let mut strain = Strain::new(now);
        strain.answered(ms(1.0));
        for window in 0..windows {
            strain.holds_up(now, true);
            strain.holds_up(now + WINDOW.mul_f64(waits), false);
            for _ in 0..n {
                strain.given_back(pool("m"), ran, 1, ms(1.0 + late));
            }
            now += WINDOW;
            if let Some(models) = strain.too_much(now) {
                let [(model, rate)] = &models[..] else {
                    panic!("{models:?}");
                };
                assert_eq!(*model, pool("m"));
                return Some((window, *rate));
            }
        }
        None
    }

    #[test]
    fn it_is_too_much_when_slots_stand_empty_for_calls_that_queue() {
        // As measured with 64 slots on three replicas: requests of 40 ms,
        // some 1,200 a second, and of 5 ms, 4,200 a second.
        assert_eq!(found(10, 200, 40.0, 9.0, 0.4), Some((1, 400.0)));
        assert_eq!(found(10, 700, 5.0, 4.0, 0.25), Some((1, 1400.0)));
        // Of 100 ms, 600 a second.
        assert_eq!(found(10, 100, 100.0, 4.0, 0.12), None);
        // Requests of 3 s lose nothing by it, however long it takes.
        assert_eq!(found(10, 100, 3000.0, 30.0, 1.0), None);
        // Few short ones find the way free.
        assert_eq!(found(10, 20, 5.0, 2.0, 0.02), None);
        // Hardly any are no measure.
        assert_eq!(found(10, 5, 5.0, 9.0, 1.0), None);
    }

    /// A model with long requests has nearly all the slot time, so in the sum
    /// what the short ones of another lose is next to nothing.
    #[test]
    fn long_requests_beside_do_not_hide_it() {
        // So many short ones of so long that lose so much each.
        let beside = |n: usize, ran: f64, late: f64, waits: f64| {
            let mut now = Instant::now();
            let mut strain = Strain::new(now);
            strain.answered(ms(1.0));
            let mut found = Vec::new();
            for _ in 0..2 {
                strain.holds_up(now, true);
                strain.holds_up(now + WINDOW.mul_f64(waits), false);
                for _ in 0..15 {
                    strain.given_back(pool("chat"), 3000.0, 1, ms(late + 1.0));
                }
                for _ in 0..n {
                    strain.given_back(pool("embeddings"), ran, 1, ms(late + 1.0));
                }
                now += WINDOW;
                found.push(strain.too_much(now));
            }
            found
        };
        // It is the short ones that are set aside.
        let embeddings = vec![(pool("embeddings"), 870.0)];
        assert_eq!(beside(435, 64.0, 13.0, 0.7), [None, Some(embeddings)]);
        // Too little beside them, which it would not be if there was nothing
        // else.
        assert_eq!(beside(100, 40.0, 6.0, 0.35), [None, None]);
        assert_eq!(found(2, 100, 40.0, 6.0, 0.35), Some((1, 200.0)));
    }

    #[test]
    fn those_with_the_most_requests_go_first() {
        let background = PoolKey::Background("c".into());
        let of = |all: &[(PoolKey, usize)]| {
            let mut now = Instant::now();
            let mut strain = Strain::new(now);
            strain.answered(ms(1.0));
            loop {
                strain.holds_up(now, true);
                for (pool, n) in all {
                    for _ in 0..*n {
                        strain.given_back(pool.clone(), 5.0, 1, ms(9.0));
                    }
                }
                now += WINDOW;
                if let Some(models) = strain.too_much(now) {
                    break models;
                }
            }
        };
        let (a, b, c) = (pool("a"), pool("b"), pool("c"));
        let all = [(a.clone(), 100), (b.clone(), 40), (c.clone(), 40)];
        assert_eq!(of(&all), [(a.clone(), 200.0)]);
        // A model's background work counts for it.
        let all = [(a.clone(), 50), (b, 40), (c.clone(), 20), (background, 40)];
        assert_eq!(of(&all), [(c, 120.0), (a, 100.0)]);
    }

    #[test]
    fn the_way_there_does_not_count() {
        let mut now = Instant::now();
        let mut strain = Strain::new(now);
        strain.answered(ms(10.0));
        for _ in 0..10 {
            strain.holds_up(now, true);
            for _ in 0..100 {
                strain.given_back(pool("m"), 40.0, 1, ms(12.0));
            }
            now += WINDOW;
            assert_eq!(strain.too_much(now), None);
        }
    }

    #[test]
    fn one_bad_moment_is_not_too_much() {
        let mut now = Instant::now();
        let mut strain = Strain::new(now);
        strain.answered(ms(1.0));
        for window in 0..10 {
            let bad = window % 2 == 0;
            strain.holds_up(now, bad);
            for _ in 0..100 {
                strain.given_back(pool("m"), 40.0, 1, ms(if bad { 60.0 } else { 2.0 }));
            }
            now += WINDOW;
            strain.holds_up(now, false);
            assert_eq!(strain.too_much(now), None, "{window}");
        }
        // Nor is what a long pause leaves behind.
        strain.holds_up(now, true);
        for _ in 0..2 {
            for _ in 0..100 {
                strain.given_back(pool("m"), 40.0, 1, ms(60.0));
            }
            now += WINDOW * 5;
            assert_eq!(strain.too_much(now), None);
        }
    }
}
