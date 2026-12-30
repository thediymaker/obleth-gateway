//! Models that are left out of the cluster's order for a while.
//!
//! The order costs the backend more than claims do. When slots stand empty
//! because calls queue (see [`strain`](super::strain)), the models whose
//! requests are the most by number are set aside: the backend keeps the list,
//! every answer of the order names it ([`OrderReply::aside`]), and each
//! replica takes it up with a report. From then on requests of these models
//! make claims for slots, each replica deciding by its own queues, and all
//! other models keep the one order.
//!
//! The replica that found it too much looks after the model: once requests of
//! it end here half as often as then it says no more that it is to stay
//! aside, and in any case after some time, in case it was the backend that
//! was slow: later each time that repeats, for each model by itself. When the
//! time that was said last is over all replicas take the model back.

use super::ordered::MAX_REST;
use super::*;
use crate::cluster::{aside_name, ALL_ASIDE};

/// How often it is looked at whether there are fewer requests is this part of
/// the time that a replica stays out of an order that fails
/// ([`SharedSlotsConfig::order_rest`]), or a multiple of it when it repeats: a
/// load that comes and goes is then judged over longer. A model comes back at
/// the latest after so many looks.
const LOOKS: u32 = 6;
/// So much fewer requests than then are fewer.
const LESS: f64 = 0.5;
/// More models than this are not told apart: then all are set aside.
const MAX_ASIDE: usize = 32;
/// How long to wait before asking again whether a model has come back.
const ASK_AGAIN: Duration = Duration::from_millis(200);

/// A model that this replica has set aside.
struct Kept {
    /// How many of its requests ended here in a second then.
    rate: f64,
    /// When that was last looked at, and how many have ended since.
    looked: Instant,
    ended: u64,
    /// How often that is, and when next.
    every: Duration,
    next_look: Instant,
    at_latest: Instant,
}

/// How many times in a row a model has been set aside, by whichever replica,
/// and since when it is back.
struct Rest {
    times: u32,
    back_since: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Aside {
    /// Whose requests make claims here, by [`aside_name`]: those that the
    /// answer to the last report named, and until when at least.
    names: HashMap<String, Instant>,
    /// To be said with the next poll.
    to_set: Vec<(String, Duration)>,
    kept: HashMap<String, Kept>,
    rests: HashMap<String, Rest>,
}

impl Aside {
    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(super) fn has(&self, key: &PoolKey) -> bool {
        !self.names.is_empty()
            && (self.names.contains_key(ALL_ASIDE)
                || self.names.contains_key(&aside_name(&key.slot_id())))
    }

    /// Whether an answer names others than those this replica goes by. If
    /// not, for how long it is.
    pub(super) fn differs(&mut self, said: &[(String, u64)], now: Instant) -> bool {
        if said.len() != self.names.len() || said.iter().any(|(n, _)| !self.names.contains_key(n)) {
            return true;
        }
        for (name, ms) in said {
            self.names
                .insert(name.clone(), now + Duration::from_millis(*ms));
        }
        false
    }

    /// Go by those an answer to a report named.
    pub(super) fn take_up(&mut self, said: &[(String, u64)], now: Instant) {
        let until = |ms: &u64| now + Duration::from_millis(*ms);
        for (name, _) in said.iter().filter(|(n, _)| !self.names.contains_key(n)) {
            let rest = self.rests.entry(name.clone()).or_insert(Rest {
                times: 0,
                back_since: None,
            });
            (rest.times, rest.back_since) = (rest.times.saturating_add(1), None);
        }
        for name in self.names.keys() {
            if !said.iter().any(|(n, _)| n == name) {
                is_back(&mut self.rests, name, now);
            }
        }
        self.names = said.iter().map(|(n, ms)| (n.clone(), until(ms))).collect();
        self.to_set.retain(|(name, _)| self.kept.contains_key(name));
        let (names, to_set) = (&self.names, &self.to_set);
        self.kept.retain(|name, _| {
            names.contains_key(name) || to_set.iter().any(|(said, _)| said == name)
        });
    }

    /// The order no longer decides here.
    pub(super) fn stop(&mut self, now: Instant) {
        for name in self.names.drain().map(|(name, _)| name) {
            is_back(&mut self.rests, &name, now);
        }
        self.to_set.clear();
        self.kept.clear();
    }

    /// Set `name` aside, whose requests end `rate` times a second here;
    /// `first`: for so long the first time. When it is looked at.
    fn set(&mut self, name: &str, rate: f64, first: Duration, now: Instant) -> Duration {
        self.rests.retain(|_, r| {
            r.back_since
                .is_none_or(|t| now.saturating_duration_since(t) <= first * LOOKS * 10)
        });
        let times = self.rests.get(name).map_or(0, |r| r.times);
        let next = first * MAX_REST.min(1 << times.min(16));
        self.kept.insert(
            name.to_string(),
            Kept {
                rate,
                looked: now,
                ended: 0,
                every: next,
                next_look: now + next,
                at_latest: now + next * LOOKS,
            },
        );
        self.say(name, next, first);
        next
    }

    /// It is to stay aside until the look after `wait`, and somewhat longer:
    /// that has to be said in time.
    fn say(&mut self, name: &str, wait: Duration, first: Duration) {
        self.to_set.retain(|(known, _)| known != name);
        self.to_set.push((name.to_string(), wait + first / 2));
    }

    pub(super) fn take_said(&mut self) -> Vec<(String, Duration)> {
        std::mem::take(&mut self.to_set)
    }

    /// A request of `key` has ended here.
    pub(super) fn count_ended(&mut self, key: &PoolKey) {
        if self.kept.is_empty() {
            return;
        }
        for name in [ALL_ASIDE, &aside_name(&key.slot_id())] {
            if let Some(kept) = self.kept.get_mut(name) {
                kept.ended += 1;
            }
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let looks = self.kept.values().map(|k| k.next_look);
        looks.chain(self.names.values().copied()).min()
    }

    /// Look whether requests of the models that this replica set aside have
    /// become fewer, and say that the others stay so. Whether there is
    /// something to ask or to say.
    fn look(&mut self, first: Duration, now: Instant) -> bool {
        let due = |k: &Kept| k.next_look <= now;
        let due: Vec<String> = self
            .kept
            .iter()
            .filter(|(_, k)| due(k))
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            let kept = self.kept.get_mut(&name).expect("just seen");
            let took = now.saturating_duration_since(kept.looked).as_secs_f64();
            let rate = kept.ended as f64 / took.max(0.001);
            let every = kept.every;
            (kept.looked, kept.ended, kept.next_look) = (now, 0, now + every);
            if now < kept.at_latest && rate > kept.rate * LESS {
                self.say(&name, every, first);
            } else {
                self.kept.remove(&name);
            }
        }
        let mut over = false;
        for until in self.names.values_mut().filter(|t| **t <= now) {
            // The answer no longer names it.
            *until = now + ASK_AGAIN;
            over = true;
        }
        over || !self.to_set.is_empty()
    }
}

fn is_back(rests: &mut HashMap<String, Rest>, name: &str, now: Instant) {
    if let Some(rest) = rests.get_mut(name) {
        rest.back_since = Some(now);
    }
}

impl Scheduler {
    pub(super) fn is_aside(&self, key: &PoolKey) -> bool {
        self.shared.as_ref().is_some_and(|s| s.order.aside.has(key))
    }

    /// Whether the cluster's order decides who goes next in `key`'s pool.
    pub(super) fn ordered_in(&self, key: &PoolKey) -> bool {
        self.ordered() && !self.is_aside(key)
    }

    /// Whether some pools make claims although there is an order.
    pub(super) fn some_aside(&self) -> bool {
        self.shared
            .as_ref()
            .is_some_and(|s| !s.order.aside.is_empty())
    }

    /// Whether anyone here waits, or is to wait, in the cluster's order.
    pub(super) fn waits_in_order(&self) -> bool {
        self.queued_total > 0
            && (!self.some_aside()
                || self
                    .pools
                    .iter()
                    .any(|(key, p)| p.queued_total > 0 && !self.is_aside(key)))
    }

    /// Every call is answered, but slots wait for them for too long, and these
    /// models have the most of them: their interactive pools, and how many
    /// requests end there in a second.
    pub(super) fn set_models_aside(&mut self, models: Vec<(PoolKey, f64)>, now: Instant) {
        let Some(s) = self.shared.as_mut() else {
            return;
        };
        let first = s.config.order_rest / LOOKS;
        let aside = &mut s.order.aside;
        let too_many = aside.names.len() + models.len() > MAX_ASIDE;
        let models: Vec<(String, f64)> = if too_many {
            let rate = models.iter().map(|(_, rate)| rate).sum();
            vec![(ALL_ASIDE.to_string(), rate)]
        } else {
            models.iter().map(|(k, r)| (k.slot_id(), *r)).collect()
        };
        for (name, rate) in models {
            let look = aside.set(&name, rate, first, now);
            self.stats
                .order
                .times_set_aside
                .fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                model = shown(&name),
                requests_per_sec = rate.round(),
                look_every_secs = look.as_secs(),
                back_in_secs_at_most = look.as_secs() * u64::from(LOOKS),
                "requests of this model are too short and too many for the shared fairshare \
                 order: slots stand empty while the backend works it out; until there are \
                 fewer, each gateway decides by itself who goes next for this model"
            );
        }
        s.order.strain.restart(now);
        s.order.ask_now();
        self.order_due = true;
    }

    /// Which models the answer to a report names. Those that this replica had
    /// in line go on by its own queues, from what the cluster knew.
    pub(super) fn take_up_aside(&mut self, said: &[(String, u64)], now: Instant) -> Vec<PoolKey> {
        let before: Vec<PoolKey> = self
            .pools
            .keys()
            .filter(|k| self.is_aside(k))
            .cloned()
            .collect();
        let Some(s) = self.shared.as_mut() else {
            return Vec::new();
        };
        let was_empty = s.order.aside.is_empty();
        s.order.aside.take_up(said, now);
        if was_empty && said.is_empty() {
            return Vec::new();
        }
        s.order.strain.restart(now);
        let aside = &s.order.aside;
        for (key, pool) in self.pools.iter_mut().filter(|(key, _)| aside.has(key)) {
            if !before.contains(key) {
                pool.adopt_copy();
                pool.probing = false;
            }
            pool.leave_line();
        }
        let mut names: Vec<String> = said.iter().map(|(n, _)| shown(n).to_string()).collect();
        names.sort_unstable();
        self.show_aside(names);
        for key in self.pools.keys().filter(|k| self.is_aside(k)) {
            self.publish_model_load(key);
        }
        before.into_iter().filter(|k| !self.is_aside(k)).collect()
    }

    pub(super) fn show_aside(&self, names: Vec<String>) {
        let mut shown = self.stats.order.set_aside.lock().unwrap();
        if *shown != names {
            if names.is_empty() {
                tracing::info!("every model is in the shared fairshare order again");
            } else {
                tracing::info!(
                    models = names.join(", "),
                    "each gateway decides by itself who goes next for these models; all others \
                     are in the shared fairshare order"
                );
            }
            *shown = names;
        }
    }

    pub(super) fn look_at_aside(&mut self, now: Instant) {
        if let Some(s) = self.shared.as_mut() {
            if s.order.aside.look(s.config.order_rest / LOOKS, now) {
                s.order.ask_now();
                self.order_due = true;
            }
        }
    }
}

/// The model of a name in the list, as dashboards and logs call it.
fn shown(name: &str) -> &str {
    match name {
        "u" => crate::UNROUTED_POOL,
        name => name.strip_prefix("m:").unwrap_or(name),
    }
}
