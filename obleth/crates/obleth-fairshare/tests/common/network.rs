//! A network between a gateway and the backend: every call and every answer
//! takes its time, and answers can be lost, calls held up, gateways frozen.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::{OrderAnswer, OrderUsage};
use obleth_fairshare::shared::*;
use obleth_fairshare::view::{PeerViews, ReplicaView};
use obleth_fairshare::PoolHoldings;
use tokio::sync::oneshot;
use uuid::Uuid;

/// Wakes at a time given to well under a tenth of a millisecond, which
/// tokio's timer is not made for.
struct Clock {
    due: Mutex<BinaryHeap<Due>>,
    changed: Condvar,
}

struct Due(Reverse<(Instant, u64)>, oneshot::Sender<()>);

impl PartialEq for Due {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Due {}
impl PartialOrd for Due {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Due {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl Clock {
    fn start() -> Arc<Clock> {
        let clock = Arc::new(Clock {
            due: Mutex::default(),
            changed: Condvar::new(),
        });
        let weak = Arc::downgrade(&clock);
        std::thread::spawn(move || Clock::run(&weak));
        clock
    }

    fn run(clock: &Weak<Clock>) {
        while let Some(clock) = clock.upgrade() {
            let mut due = clock.due.lock().unwrap();
            let now = Instant::now();
            while due.peek().is_some_and(|d| d.0 .0 .0 <= now) {
                let _ = due.pop().unwrap().1.send(());
            }
            let next = due.peek().map_or(Duration::from_millis(50), |d| {
                (d.0 .0 .0 - now).min(Duration::from_millis(50))
            });
            drop(clock.changed.wait_timeout(due, next).unwrap());
        }
    }

    async fn sleep(&self, time: Duration) {
        if time.is_zero() {
            return;
        }
        static TURN: AtomicU64 = AtomicU64::new(0);
        let (tx, rx) = oneshot::channel();
        let turn = TURN.fetch_add(1, Ordering::Relaxed);
        let at = Instant::now() + time;
        self.due.lock().unwrap().push(Due(Reverse((at, turn)), tx));
        self.changed.notify_one();
        let _ = rx.await;
    }
}

/// What a call of the order is to suffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Fine,
    /// It is applied, and reported as failed.
    ReportedFailed,
    /// It is applied, and never answered.
    Unanswered,
    /// It gets there only after this long; nobody hears the answer.
    Late(Duration),
    /// It takes this long to get there, so that later calls overtake it, and
    /// is answered then.
    Overtaken(Duration),
    /// It is applied at once and answered after this long.
    AnsweredLate(Duration),
    /// The script fails and changes nothing.
    ScriptFails,
    /// Nothing gets there.
    Lost,
    /// It is applied, and the answer says that something is left to do.
    More,
}

type Rule = Box<dyn FnMut(&OrderCall) -> Fate + Send>;

/// A backend that runs one call of the order after the other, each taking so
/// long for every request it names.
#[derive(Clone)]
pub struct Lane(pub Arc<tokio::sync::Mutex<()>>, pub Duration);

/// What was sent, in the order it was: the epoch and the call.
pub type Sent = Arc<Mutex<Vec<(u64, OrderCall)>>>;

/// One gateway's way to `backend`.
#[derive(Clone)]
pub struct Network {
    backend: Arc<dyn SharedSlots>,
    clock: Arc<Clock>,
    /// One way, in microseconds.
    trip: Arc<AtomicU64>,
    rule: Arc<Mutex<Option<Rule>>>,
    sent: Option<Sent>,
    lane: Arc<Mutex<Option<Lane>>>,
    /// Calls of the order.
    pub calls: Arc<AtomicUsize>,
    others: Arc<AtomicUsize>,
    /// Of how many tenants and keys the standings were read, call by call.
    pub read: Arc<Mutex<Vec<usize>>>,
}

impl Network {
    /// `round_trip`: from asking to the answer.
    pub fn new(backend: Arc<dyn SharedSlots>, round_trip: Duration) -> Self {
        Network {
            backend,
            clock: Clock::start(),
            trip: Arc::new(AtomicU64::new(round_trip.as_micros() as u64 / 2)),
            rule: Arc::default(),
            sent: None,
            lane: Arc::default(),
            calls: Arc::default(),
            others: Arc::default(),
            read: Arc::default(),
        }
    }

    /// Keep a list of what is sent.
    pub fn recording(mut self) -> (Self, Sent) {
        let sent = Sent::default();
        self.sent = Some(sent.clone());
        (self, sent)
    }

    /// Decide what becomes of each call of the order from now on.
    pub fn rule(&self, rule: impl FnMut(&OrderCall) -> Fate + Send + 'static) {
        *self.rule.lock().unwrap() = Some(Box::new(rule));
    }

    /// Calls of the order go one after the other with those of all networks
    /// that share `lane`.
    pub fn queue_in(&self, lane: &Lane) {
        *self.lane.lock().unwrap() = Some(lane.clone());
    }

    pub fn no_rule(&self) {
        *self.rule.lock().unwrap() = None;
    }

    /// Calls of any kind.
    pub fn all(&self) -> usize {
        self.calls.load(Ordering::Relaxed) + self.others.load(Ordering::Relaxed)
    }

    pub async fn way(&self) {
        let us = self.trip.load(Ordering::Relaxed);
        self.clock.sleep(Duration::from_micros(us)).await;
    }

    fn there_and_back<T: Send + 'static, E: Send + 'static>(
        &self,
        ask: impl FnOnce(&dyn SharedSlots) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send>>
            + Send
            + 'static,
    ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send>> {
        self.others.fetch_add(1, Ordering::Relaxed);
        let this = self.clone();
        Box::pin(async move {
            this.way().await;
            let answer = ask(&*this.backend).await;
            this.way().await;
            answer
        })
    }
}

impl SharedSlots for Network {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)> {
        self.there_and_back(|b| b.acquire(claim))
    }
    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts> {
        self.there_and_back(|b| b.release(slot))
    }
    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)> {
        self.there_and_back(|b| b.hold(slot, hold))
    }
    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome> {
        self.there_and_back(|b| b.reconcile(holdings))
    }
    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)> {
        self.there_and_back(|b| b.totals(pools))
    }
    fn publish_view(&self, view: ReplicaView, ttl: Duration) -> SlotFuture<()> {
        self.there_and_back(move |b| b.publish_view(view, ttl))
    }
    fn peer_views(&self) -> SlotFuture<PeerViews> {
        self.there_and_back(|b| b.peer_views())
    }

    fn order(&self, by: OrderBy, call: OrderCall) -> OrderFuture<OrderAnswer> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if let Some(sent) = &self.sent {
            sent.lock().unwrap().push((by.epoch, call.clone()));
        }
        let fate = match self.rule.lock().unwrap().as_mut() {
            Some(rule) => rule(&call),
            None => Fate::Fine,
        };
        let this = self.clone();
        let failed = |text: &str| OrderError::Backend(text.into());
        let lane = this.lane.lock().unwrap().clone();
        Box::pin(async move {
            this.way().await;
            if let Some(Lane(lane, each)) = lane {
                let named = call.ended().len() + call.arrived().len();
                let _turn = lane.lock().await;
                this.clock.sleep(each * named.max(1) as u32).await;
            }
            let ask = this.backend.clone();
            match fate {
                Fate::Fine => {
                    let answer = ask.order(by, call).await;
                    this.way().await;
                    answer
                }
                Fate::ReportedFailed => {
                    let _ = ask.order(by, call).await;
                    this.way().await;
                    Err(failed("connection reset"))
                }
                Fate::Unanswered => {
                    let _ = ask.order(by, call).await;
                    std::future::pending().await
                }
                Fate::Late(by_then) => {
                    // The caller gives up on it; the call does not.
                    tokio::spawn(async move {
                        tokio::time::sleep(by_then).await;
                        let _ = ask.order(by, call).await;
                    });
                    this.way().await;
                    Err(failed("timed out"))
                }
                Fate::Overtaken(by_then) => {
                    tokio::time::sleep(by_then).await;
                    ask.order(by, call).await
                }
                Fate::AnsweredLate(by_then) => {
                    let answer = ask.order(by, call).await;
                    tokio::time::sleep(by_then).await;
                    answer
                }
                Fate::ScriptFails => {
                    this.way().await;
                    Err(OrderError::Script("attempt to index a nil value".into()))
                }
                Fate::Lost => std::future::pending().await,
                Fate::More => {
                    let answer = ask.order(by, call).await;
                    this.way().await;
                    answer.map(|answer| {
                        answer.map(|mut reply| {
                            reply.more = true;
                            reply
                        })
                    })
                }
            }
        })
    }

    fn order_usage(
        &self,
        algorithm: FairshareAlgorithm,
        pool: String,
        tenants: Vec<Uuid>,
        keys: Vec<Uuid>,
    ) -> OrderFuture<OrderUsage> {
        self.read.lock().unwrap().push(tenants.len() + keys.len());
        self.there_and_back(move |b| b.order_usage(algorithm, pool, tenants, keys))
    }
}
