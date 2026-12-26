//! This gateway's place among the live ones: its heartbeat, and what it
//! hears from the others.
//!
//! Each process registers a heartbeat in Redis under a unique instance id and
//! refreshes it every `interval`; the reply carries the number of unexpired
//! heartbeats, which is handed to [`FairShare::set_fleet`]. With shared
//! slots on, more than one live replica switches admissions to cluster-wide
//! slots; otherwise (and in fallback) the count divides the limits. The same
//! script call reclaims the shared slots of any replica whose heartbeat has
//! expired. That is one small script call per interval, nothing on the
//! request path. A failed heartbeat keeps the last count (see
//! [`ReplicaTracker`]), so a Redis outage freezes the count instead of
//! resizing pools, and a replica that never got a count acts as if it were
//! alone.
//!
//! # The shared order
//! With [`SharedSlotsConfig::shared_order`] the heartbeat also says that this
//! gateway takes part in the one order of waiting requests, and its reply
//! says whether all that are live do. Only then does the order decide. A
//! gateway that does not (one of v2.17.0 or earlier, one with the switch off,
//! one that ranks by the other algorithm) puts all of them on slot claims:
//! the next call of the order is refused. Once the last such gateway is gone,
//! each hears so from its next heartbeat, which until then comes every
//! [`JOINING`]. A gateway that finds the order more than Redis can do takes no
//! part for a while either, and says so with a heartbeat at once.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::OrderLive;
use obleth_fairshare::{FairShare, ReplicaTracker, SharedSlotsConfig, Stats};
use obleth_redis::{RedisError, RedisSlots, RedisStore, SlotKeys};
use tokio::task::JoinHandle;
use tokio::time::Instant;

type RedisResult<T> = Result<T, RedisError>;

/// How often a gateway beats, at least, while it could be in the shared
/// order and is not. Those that are in it get every slot that comes free
/// until all are.
const JOINING: Duration = Duration::from_secs(1);

/// This process's heartbeat identity, which is also its shared-slot holder
/// id: the host name (the pod name under
/// Kubernetes) plus a random suffix, so a restarted pod that reuses its name
/// never refreshes the previous process's entry.
pub(crate) fn instance_id() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "obleth".into());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("{host}-{}", &suffix[..8])
}

/// What a gateway needs to take its place among the live ones.
#[derive(Clone)]
pub(crate) struct Fleet {
    pub(crate) redis: RedisStore,
    pub(crate) keys: SlotKeys,
    pub(crate) instance: String,
    pub(crate) interval: Duration,
    pub(crate) ttl: Duration,
    /// Takes part in the shared order, ranking by this.
    pub(crate) order: Option<FairshareAlgorithm>,
}

impl Fleet {
    /// Enforce the limits cluster-wide, and hear of slots that come free on
    /// other gateways.
    fn share_slots(&self, fairshare: &FairShare, config: SharedSlotsConfig) {
        let config = SharedSlotsConfig {
            shared_order: self.order.is_some(),
            ..config
        };
        let (redis, instance) = (self.redis.clone(), self.instance.clone());
        let backend = RedisSlots::with_keys(redis, instance, self.keys.clone());
        fairshare.enable_shared_slots(Arc::new(backend), config);
        tokio::spawn(listen_for_releases(self.clone(), fairshare.clone()));
        if self.order.is_some() {
            tokio::spawn(listen_for_pokes(self.clone(), fairshare.clone()));
        }
    }

    /// Refresh this gateway's heartbeat. `part`: it can take part in the
    /// shared order now. `registered`: when it last did this.
    async fn beat(self, part: bool, registered: Option<Instant>) -> RedisResult<Beat> {
        let Some(algorithm) = self.order else {
            return Ok(Beat::of(self.beat_without_order().await?));
        };
        let lapsed = match registered {
            None => false,
            Some(at) if at.elapsed() >= self.ttl => true,
            Some(_) => {
                let still = self.redis.replica_registered_in(&self.keys, &self.instance);
                !still.await?
            }
        };
        let beat = match part {
            true => self.beat_in_order(algorithm).await?,
            false => Beat::of(self.beat_beside_order().await?),
        };
        Ok(Beat { lapsed, ..beat })
    }

    async fn beat_without_order(&self) -> RedisResult<usize> {
        let beat = self
            .redis
            .replica_heartbeat_in(&self.keys, &self.instance, self.ttl);
        beat.await
    }

    async fn beat_in_order(&self, by: FairshareAlgorithm) -> RedisResult<Beat> {
        let beat = self
            .redis
            .slot_order_heartbeat(&self.keys, &self.instance, by, self.ttl);
        match beat.await {
            // Whatever is wrong with the order, this gateway is live.
            Err(e) if obleth_redis::failed_in_script(&e) => Ok(Beat {
                order: Some(Err(e.to_string())),
                ..Beat::of(self.beat_beside_order().await?)
            }),
            beat => beat.map(|found| Beat {
                ordered: found.ordered,
                order: Some(Ok(found)),
                ..Beat::of(found.live)
            }),
        }
    }

    /// Live, and no part of the order. Said every time, since a heartbeat
    /// given up for lost may have been late.
    async fn beat_beside_order(&self) -> RedisResult<usize> {
        self.redis
            .slot_order_step_out(&self.keys, &self.instance)
            .await?;
        self.beat_without_order().await
    }

    /// Take this gateway off, with every slot still on the books.
    async fn leave(&self, part: bool) -> RedisResult<()> {
        if let Some(algorithm) = self.order {
            if part {
                let gone = self
                    .redis
                    .slot_order_deregister(&self.keys, &self.instance, algorithm);
                match gone.await {
                    Err(e) if obleth_redis::failed_in_script(&e) => {}
                    gone => return gone,
                }
            }
            self.redis
                .slot_order_step_out(&self.keys, &self.instance)
                .await?;
        }
        self.redis
            .replica_deregister_in(&self.keys, &self.instance)
            .await
    }
}

/// Deliver shared-slot release wakeups from other replicas to the scheduler,
/// so a waiter here retries as soon as a slot frees anywhere. After a
/// reconnect every pool is retried, since wakeups sent meanwhile are lost;
/// the scheduler's own retry timer covers the gap either way.
async fn listen_for_releases(fleet: Fleet, fairshare: FairShare) {
    let woken = fairshare.clone();
    let on_subscribed = move |reconnected| {
        if reconnected {
            fairshare.wake_all();
        }
    };
    fleet
        .redis
        .run_slot_release_listener(&fleet.keys, move |pool| woken.wake(&pool), on_subscribed)
        .await;
}

/// Tell the scheduler when a slot is on offer to this gateway. While that
/// cannot be heard it asks by itself, more often.
async fn listen_for_pokes(fleet: Fleet, fairshare: FairShare) {
    let poked = fairshare.clone();
    let on_listening = move |listening| {
        fairshare.set_poke_listening(listening);
        if listening {
            // For what was offered meanwhile.
            fairshare.poke();
        }
    };
    let on_poke = move |turn| poked.poke_for(turn);
    fleet
        .redis
        .run_poke_listener(&fleet.keys, &fleet.instance, on_poke, on_listening)
        .await;
}

/// What a heartbeat found.
#[derive(Debug, Clone)]
struct Beat {
    /// Live gateways, this one included.
    live: usize,
    /// All of them take part in the shared order.
    ordered: bool,
    /// This gateway had been live and Redis knew nothing of it any more, so
    /// others may be missing from the count that have yet to say so too.
    lapsed: bool,
    /// What the heartbeat of the shared order answered, or why its script
    /// failed; `None` for one that takes no part.
    order: Option<Result<OrderLive, String>>,
}

impl Beat {
    fn of(live: usize) -> Self {
        Beat {
            live,
            ordered: false,
            lapsed: false,
            order: None,
        }
    }
}

/// What the heartbeats said so far.
struct Heard {
    tracker: ReplicaTracker,
    /// When the last one that was answered was sent.
    registered: Option<Instant>,
    /// Until then a lower count is not believed.
    doubt: Option<Instant>,
    ttl: Duration,
    /// The heartbeat of the shared order failed last time; logged once until
    /// it works.
    order_fails: bool,
}

impl Heard {
    fn new(ttl: Duration) -> Self {
        Heard {
            tracker: ReplicaTracker::new(),
            registered: None,
            doubt: None,
            ttl,
            order_fails: false,
        }
    }

    /// Why the shared order's heartbeat failed, if it worked the last time it
    /// was made.
    fn new_failure<'a>(
        &mut self,
        answer: Option<&'a Result<OrderLive, String>>,
    ) -> Option<&'a String> {
        let failed = answer?.as_ref().err();
        let before = std::mem::replace(&mut self.order_fails, failed.is_some());
        failed.filter(|_| !before)
    }

    /// Hand on what the heartbeat sent at `began` found.
    fn hear<E: std::fmt::Display>(
        &mut self,
        began: Instant,
        beat: Result<Beat, E>,
        fairshare: &FairShare,
    ) {
        let known = self.tracker.count();
        let result = beat.map(|mut beat| {
            self.registered = Some(began);
            if let Some(Ok(answer)) = &beat.order {
                fairshare.stats().order.heartbeat(answer);
            }
            if let Some(e) = self.new_failure(beat.order.as_ref()) {
                tracing::error!(
                    error = %e,
                    "the heartbeat of the shared fairshare order fails; every gateway decides \
                     who goes next among its own requests until it works again"
                );
            }
            if beat.lapsed {
                // Those that were live count for as long as if they had only
                // gone silent. Taken for alone, this gateway would use every
                // limit by itself while the others come back.
                self.doubt = Some(began + self.ttl);
            }
            if beat.live >= known || self.doubt.is_some_and(|until| until <= began) {
                self.doubt = None;
            }
            if self.doubt.is_some() {
                beat.live = known;
            }
            beat
        });
        let ordered = result.as_ref().is_ok_and(|beat| beat.ordered);
        let forgotten = result.as_ref().is_ok_and(|beat| beat.lapsed);
        let answered = result.is_ok();
        let changed = self.tracker.observe(result.map(|beat| beat.live));
        if let Some(replicas) = changed {
            tracing::info!(
                replicas,
                "live gateway replica count changed; resizing fairshare"
            );
        }
        // Every time: a call of the order may have told it otherwise since.
        if answered {
            fairshare.set_fleet(self.tracker.count(), ordered);
        }
        if forgotten {
            fairshare.report_again();
        }
    }
}

/// A running heartbeat. [`ReplicaHeartbeat::stop`] ends it and removes this
/// replica from the count, so the survivors grow at their next heartbeat
/// rather than one TTL later.
pub(crate) struct ReplicaHeartbeat {
    fleet: Fleet,
    stats: Arc<Stats>,
    task: JoinHandle<()>,
}

impl ReplicaHeartbeat {
    /// Heartbeat once before returning, so the scheduler is sized for the
    /// fleet before the first request, then keep heartbeating every
    /// `interval` in the background. With `slots` the limits are cluster-wide.
    /// Returns the heartbeat and the replica count the scheduler starts with.
    pub(crate) async fn start(
        fleet: Fleet,
        fairshare: FairShare,
        slots: Option<SharedSlotsConfig>,
    ) -> (Self, usize) {
        let began = Instant::now();
        // The backend takes nothing from a gateway it does not know.
        let first = fleet.clone().beat(fleet.order.is_some(), None).await;
        if let Some(config) = slots {
            fleet.share_slots(&fairshare, config);
        }
        let mut heard = Heard::new(fleet.ttl);
        heard.hear(began, first, &fairshare);
        let stats = fairshare.stats();
        let beat = {
            let (fleet, stats) = (fleet.clone(), stats.clone());
            move |registered| {
                let part = stats.order.takes_part.load(Ordering::Relaxed);
                fleet.clone().beat(part, registered)
            }
        };
        let replicas = heard.tracker.count();
        tracing::info!(
            instance = %fleet.instance,
            replicas,
            known = heard.tracker.known(),
            interval_secs = fleet.interval.as_secs(),
            ttl_secs = fleet.ttl.as_secs(),
            shared_order = fleet.order.is_some(),
            "gateway replica heartbeat started"
        );
        let task = tokio::spawn(run_heartbeats(beat, fairshare, heard, fleet.interval));
        (ReplicaHeartbeat { fleet, stats, task }, replicas)
    }

    /// Stop heartbeating and deregister, freeing any shared slot still on
    /// the books. Best effort: if Redis is down the entry simply expires
    /// after its TTL and the next live replica reclaims its slots.
    pub(crate) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        let part = self.stats.order.takes_part.load(Ordering::Relaxed);
        if let Err(e) = self.fleet.leave(part).await {
            tracing::warn!(error = %e, "replica deregister failed; the heartbeat expires on its own");
        }
    }
}

/// Heartbeat every `interval` forever, and at once when the scheduler asks
/// for it, telling the scheduler of every answer. The first comes one
/// interval in, since [`ReplicaHeartbeat::start`] has just heartbeat.
async fn run_heartbeats<F, Fut, E>(
    mut beat: F,
    fairshare: FairShare,
    mut heard: Heard,
    interval: Duration,
) where
    F: FnMut(Option<Instant>) -> Fut,
    Fut: Future<Output = Result<Beat, E>>,
    E: std::fmt::Display,
{
    let stats = fairshare.stats();
    let mut began = Instant::now();
    loop {
        let order = &stats.order;
        let joining = || {
            heard.tracker.count() > 1
                && order.takes_part.load(Ordering::Relaxed)
                && !order.on.load(Ordering::Relaxed)
        };
        // Counted from the last one's start; a slow one does not bring the
        // next forward, beyond it being due at once. Whether this gateway is
        // still to join is looked at when that would be due: the scheduler
        // has yet to hear what the last heartbeat found.
        let due = async {
            tokio::time::sleep_until(began + interval.min(JOINING)).await;
            if !joining() {
                tokio::time::sleep_until(began + interval).await;
            }
        };
        tokio::select! {
            _ = due => {}
            _ = order.changed.notified() => {}
        }
        began = Instant::now();
        let found = beat(heard.registered).await;
        heard.hear(began, found, &fairshare);
    }
}

#[cfg(test)]
mod fleet_tests;
#[cfg(test)]
mod v2_17;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use obleth_config::FairshareAlgorithm;
    use obleth_fairshare::StaticCapacity;

    async fn replicas(fs: &FairShare) -> usize {
        fs.snapshot().await.expect("snapshot").replicas
    }

    async fn wait_for_replicas(fs: &FairShare, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while replicas(fs).await != n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {n} replicas"));
    }

    #[test]
    fn instance_ids_are_unique_per_process_start() {
        let a = instance_id();
        let b = instance_id();
        assert_ne!(a, b);
        assert!(!a.is_empty() && !a.contains(char::is_whitespace), "{a}");
    }

    /// The loop follows the count Redis reports, keeps the last one while
    /// Redis is down, and follows again once it answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_loop_resizes_on_change_and_holds_through_an_outage() {
        let fs = FairShare::start(
            Arc::new(StaticCapacity::new(64)),
            FairshareAlgorithm::Weighted,
            8,
        );
        let script: Arc<Mutex<VecDeque<Result<usize, &'static str>>>> = Arc::new(Mutex::new(
            [Ok(3), Ok(3), Err("down"), Err("down"), Err("down"), Ok(2)].into(),
        ));
        // The scheduler's count as each heartbeat starts.
        let seen = Arc::new(Mutex::new(Vec::<usize>::new()));
        let beat = {
            let script = script.clone();
            let seen = seen.clone();
            let stats = fs.stats();
            move |_| {
                seen.lock()
                    .unwrap()
                    .push(stats.replicas.load(std::sync::atomic::Ordering::Relaxed));
                let next = script.lock().unwrap().pop_front().unwrap_or(Ok(2));
                async move { next.map(Beat::of) }
            }
        };
        let task = tokio::spawn(run_heartbeats(
            beat,
            fs.clone(),
            Heard::new(Duration::from_secs(15)),
            Duration::from_millis(10),
        ));

        wait_for_replicas(&fs, 3).await;
        wait_for_replicas(&fs, 2).await;
        task.abort();
        let seen = seen.lock().unwrap().clone();
        let first_three = seen.iter().position(|n| *n == 3).expect("reached 3");
        let after = &seen[first_three..];
        assert!(
            after.iter().all(|n| *n == 3 || *n == 2),
            "the outage never drops the count back to 1: {seen:?}"
        );
        assert!(
            after.iter().filter(|n| **n == 3).count() >= 3,
            "3 holds through the failed heartbeats: {seen:?}"
        );
    }

    /// Redis down from the first heartbeat: the scheduler stays at 1, the
    /// per-process sizing of a single replica.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redis_down_from_the_start_keeps_one_replica() {
        let fs = FairShare::start(
            Arc::new(StaticCapacity::new(64)),
            FairshareAlgorithm::Weighted,
            8,
        );
        let calls = Arc::new(Mutex::new(0usize));
        let beat = {
            let calls = calls.clone();
            move |_| {
                *calls.lock().unwrap() += 1;
                async { Err::<Beat, _>("connection refused") }
            }
        };
        let task = tokio::spawn(run_heartbeats(
            beat,
            fs.clone(),
            Heard::new(Duration::from_secs(15)),
            Duration::from_millis(5),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while *calls.lock().unwrap() < 3 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("heartbeats keep running");
        assert_eq!(replicas(&fs).await, 1);
        task.abort();
    }

    /// A gateway joining the shared order makes its next heartbeat early even
    /// if the scheduler hears only after the last one that it takes part.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_pause_of_a_joining_gateway_is_short() {
        let fs = FairShare::start(
            Arc::new(StaticCapacity::new(64)),
            FairshareAlgorithm::Weighted,
            8,
        );
        let calls = Arc::new(Mutex::new(0usize));
        let beat = {
            let calls = calls.clone();
            move |_| {
                *calls.lock().unwrap() += 1;
                async { Ok::<_, &str>(Beat::of(2)) }
            }
        };
        let mut heard = Heard::new(Duration::from_secs(90));
        heard.hear(Instant::now(), Ok::<_, &str>(Beat::of(2)), &fs);
        let made = || *calls.lock().unwrap();
        let interval = Duration::from_secs(30);
        let task = tokio::spawn(run_heartbeats(beat, fs.clone(), heard, interval));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let order = &fs.stats().order;
        order.takes_part.store(true, Ordering::Relaxed);
        tokio::time::sleep(JOINING * 2 + JOINING / 2).await;
        assert!((2..=3).contains(&made()), "{} heartbeats", made());

        // In the order there is no hurry any more.
        order.on.store(true, Ordering::Relaxed);
        let before = made();
        tokio::time::sleep(JOINING * 2).await;
        assert!(made() <= before + 1, "{} after {before}", made());
        task.abort();
    }

    /// What fails in Redis is an error once, not with every heartbeat, and
    /// again after it worked in between.
    #[test]
    fn a_failing_order_is_logged_once() {
        let mut heard = Heard::new(Duration::from_secs(15));
        let fails = Some(Err("wrong type".to_string()));
        let works = Some(Ok(OrderLive::default()));
        let mut logged = |answer: &Option<_>| heard.new_failure(answer.as_ref()).is_some();
        assert!(!logged(&works));
        assert!(logged(&fails));
        assert!(!logged(&fails));
        // No part in the order says nothing about it.
        assert!(!logged(&None));
        assert!(!logged(&fails));
        assert!(!logged(&works));
        assert!(logged(&fails));
    }

    /// Two replicas against the test Redis: each sees the other, and when
    /// one stops (cleanly here) the survivor grows back to the full size.
    /// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_replicas_split_the_pools_and_the_survivor_grows_back() {
        let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
            eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
            return;
        };
        let redis = RedisStore::connect(&url).await.expect("connect");
        let start = || {
            FairShare::start(
                Arc::new(StaticCapacity::new(64)),
                FairshareAlgorithm::Weighted,
                8,
            )
        };
        let (fs_a, fs_b) = (start(), start());
        let interval = Duration::from_millis(50);
        let ttl = Duration::from_millis(400);
        // Shares the live key with any other gateway pointed at this Redis;
        // compare against the count before this test's replicas joined.
        let fleet = || Fleet {
            redis: redis.clone(),
            keys: SlotKeys::default(),
            instance: instance_id(),
            interval,
            ttl,
            order: None,
        };
        let (a, _) = ReplicaHeartbeat::start(fleet(), fs_a.clone(), None).await;
        let base = replicas(&fs_a).await;
        let (b, n) = ReplicaHeartbeat::start(fleet(), fs_b.clone(), None).await;
        assert_eq!(n, base + 1);
        wait_for_replicas(&fs_a, base + 1).await;

        // b crashes: no deregister, its heartbeat just stops. a gets the
        // whole pool back once b's entry expires, about one TTL later.
        let crashed = std::time::Instant::now();
        b.task.abort();
        wait_for_replicas(&fs_a, base).await;
        assert!(
            crashed.elapsed() < ttl + interval * 4,
            "capacity came back after {:?}",
            crashed.elapsed()
        );
        a.stop().await;
    }
}
