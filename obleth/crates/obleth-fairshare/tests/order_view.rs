//! What a gateway tells of the shared order: which order is in use and why,
//! and a queue that is the cluster's.

mod common;

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use obleth_config::FairshareAlgorithm::{self, Hierarchical, Weighted};
use obleth_fairshare::{
    AdmitRequest, FairShare, InMemoryCluster, OrderKind, OrderState, PoolKey, ServerLoad,
    SharedSlotsConfig, StaticCapacity,
};
use uuid::Uuid;

fn config(shared_order: bool) -> SharedSlotsConfig {
    SharedSlotsConfig {
        view_interval: Duration::from_millis(20),
        recovery_interval: Duration::from_millis(50),
        shared_order,
        ..SharedSlotsConfig::default()
    }
}

/// Wait until `probe` gives `expected`.
async fn until<T: PartialEq + std::fmt::Debug>(expected: T, mut probe: impl AsyncFnMut() -> T) {
    let mut last = probe().await;
    for _ in 0..1_000 {
        if last == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        last = probe().await;
    }
    assert_eq!(last, expected);
}

async fn order(fs: &FairShare) -> (OrderState, bool) {
    match fs.cluster_snapshot().await {
        Ok(cluster) => (cluster.order, cluster.ordered),
        Err(_) => (fs.stats().order_state(), false),
    }
}

/// `n` gateways that rank by `algorithms` and are told that all are live, and
/// whether all take part.
fn fleet(
    cluster: &InMemoryCluster,
    gateways: &[(bool, FairshareAlgorithm)],
    ordered: bool,
) -> Vec<FairShare> {
    let n = gateways.len();
    let one = |(i, (part, algorithm)): (usize, &(bool, FairshareAlgorithm))| {
        let ceiling = std::sync::Arc::new(StaticCapacity::new(64));
        let fs = FairShare::start(ceiling, *algorithm, 32);
        let name = format!("gw-{i}");
        common::connect(cluster, &fs, &name, n, *algorithm, &config(*part));
        fs.set_fleet(n, ordered);
        fs
    };
    gateways.iter().enumerate().map(one).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_says_which_order_is_in_use() {
    let cluster = InMemoryCluster::new();
    let on = fleet(&cluster, &[(true, Hierarchical); 3], true);
    for fs in &on {
        until((OrderState::On, true), async || order(fs).await).await;
    }
    // Alone it has one queue anyway.
    on[0].set_fleet(1, true);
    until((OrderState::Alone, false), async || order(&on[0]).await).await;

    let off = fleet(&InMemoryCluster::new(), &[(false, Hierarchical); 2], false);
    for fs in &off {
        until((OrderState::Off, false), async || order(fs).await).await;
    }
}

/// The gateway that is waited for may be of an earlier release, have the
/// switch off, or rank by the other algorithm. It knows of no order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_says_how_many_it_waits_for() {
    let cluster = InMemoryCluster::new();
    let parts = [
        (true, Hierarchical),
        (true, Hierarchical),
        (false, Hierarchical),
    ];
    let one_without = fleet(&cluster, &parts, false);
    for fs in &one_without[..2] {
        until((OrderState::Waiting(1), false), async || order(fs).await).await;
    }
    until((OrderState::Off, false), async || {
        order(&one_without[2]).await
    })
    .await;

    let cluster = InMemoryCluster::new();
    let parts = [(true, Hierarchical), (true, Weighted), (true, Weighted)];
    let other = fleet(&cluster, &parts, false);
    until((OrderState::Waiting(2), false), async || {
        order(&other[0]).await
    })
    .await;
    until((OrderState::Waiting(1), false), async || {
        order(&other[1]).await
    })
    .await;

    // All take part, and are not told so yet.
    let all = fleet(&InMemoryCluster::new(), &[(true, Hierarchical); 2], false);
    until((OrderState::Starting, false), async || order(&all[0]).await).await;
}

/// Without the backend it cannot tell, and says that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gateway_in_fallback_says_so() {
    let cluster = InMemoryCluster::new();
    let gws = fleet(&cluster, &[(true, Hierarchical); 2], true);
    until((OrderState::On, true), async || order(&gws[0]).await).await;
    cluster.set_failing(true);
    // A request finds out.
    let request = AdmitRequest::new(Uuid::new_v4(), "m", 1).model_cap(4);
    let _permit = gws[0].admit(request).await;
    until((OrderState::Unavailable, false), async || {
        order(&gws[0]).await
    })
    .await;
}

/// Requests that wait on one gateway make the model as busy, and the wait as
/// long, on all of them, those that have nothing there included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_queue_is_the_clusters() {
    let cluster = InMemoryCluster::new();
    let gws = common::fleet(&cluster, 3, 64, Hierarchical, &config(true));
    for fs in &gws {
        until(true, async || fs.stats().order.on.load(Relaxed)).await;
    }
    let request = |fs: &FairShare, tenant: u128| {
        let request = AdmitRequest::new(Uuid::from_u128(tenant), "m", 1);
        let request = request.key(Uuid::from_u128(tenant), 1).model_cap(2);
        let fs = fs.clone();
        tokio::spawn(async move { fs.admit(request).await.unwrap() })
    };
    // The third gateway has a pool for the model, and has seen nothing end.
    drop(request(&gws[2], 1).await.unwrap());
    for _ in 0..8 {
        let permit = request(&gws[0], 1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(permit);
    }
    let running = [
        request(&gws[0], 1).await.unwrap(),
        request(&gws[1], 2).await.unwrap(),
    ];
    // Three keys wait: the next request would be the fourth to be served, and
    // a slot comes free every 20 ms / 2.
    let waiting = [3, 4, 5].map(|tenant| request(&gws[0], tenant));
    for fs in &gws {
        until(Some(5), async || fs.model_load().get("m").copied()).await;
    }
    until(true, async || {
        let waits: Vec<_> = gws.iter().map(|fs| fs.model_wait("m")).collect();
        let wait = waits[0].unwrap_or_default().as_secs_f64();
        waits.iter().all(|w| *w == waits[0]) && (0.030..0.5).contains(&wait)
    })
    .await;
    // When it is over nobody waits for anything.
    for w in waiting {
        w.abort();
    }
    drop(running);
    for fs in &gws {
        until(None, async || fs.model_load().get("m").copied()).await;
        until(None, async || fs.model_wait("m")).await;
    }
}

/// The order is asked for some tenants and keys at a time; all are shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tenants_are_all_shown() {
    let cluster = InMemoryCluster::new();
    let gws = common::fleet(&cluster, 2, 64, Hierarchical, &config(true));
    for fs in &gws {
        until(true, async || fs.stats().order.on.load(Relaxed)).await;
    }
    let ask = |tenant: u128| {
        let request = AdmitRequest::new(Uuid::from_u128(tenant), "m", 1);
        request.key(Uuid::from_u128(tenant), 1).model_cap(1)
    };
    let running = gws[0].admit(ask(1)).await.unwrap();
    let waiting: Vec<_> = (1..=230)
        .map(|tenant| {
            let (fs, ask) = (gws[tenant as usize % 2].clone(), ask(tenant));
            tokio::spawn(async move { fs.admit(ask).await })
        })
        .collect();
    for fs in &gws {
        until((true, 230, 230, 230, 1), async || {
            let Ok(cluster) = fs.cluster_snapshot().await else {
                return (false, 0, 0, 0, 0);
            };
            let Some(pool) = cluster.pools.first() else {
                return (false, 0, 0, 0, 0);
            };
            let (mut queued, mut in_flight) = (0, 0);
            for t in &pool.tenants {
                (queued, in_flight) = (queued + t.queued, in_flight + t.in_flight);
            }
            (
                cluster.ordered,
                pool.tenants.len(),
                pool.queued,
                queued,
                in_flight,
            )
        })
        .await;
    }
    for task in waiting {
        task.abort();
    }
    drop(running);
}

/// Background work that its model's servers have no room for is not in the
/// cluster's line. It waits all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_not_in_line_yet_are_counted() {
    let cluster = InMemoryCluster::new();
    let gws = common::fleet(&cluster, 2, 64, Hierarchical, &config(true));
    for fs in &gws {
        until(true, async || fs.stats().order.on.load(Relaxed)).await;
        let full = ServerLoad {
            room: 0,
            queueing: false,
        };
        let rooms = HashMap::from([("m".to_string(), full)]);
        fs.set_server_room(rooms, Duration::from_secs(60));
    }
    let tenant = Uuid::new_v4();
    let waiting: Vec<_> = (0..5)
        .map(|_| {
            let fs = gws[0].clone();
            let request = AdmitRequest::new(tenant, "m", 1).model_cap(8);
            tokio::spawn(async move { fs.admit_to(PoolKey::Background("m".into()), request).await })
        })
        .collect();
    let line = PoolKey::Background("m".into()).slot_id();
    for fs in &gws {
        until(Some((5, vec![5], vec![5], vec![5])), async || {
            let snap = fs.cluster_snapshot().await.ok()?;
            assert!(snap.ordered);
            let p = snap.pools.iter().find(|p| p.queued > 0)?;
            let groups = p.groups.iter().map(|g| g.queued).collect();
            let tenants = p.tenants.iter().map(|t| t.queued).collect();
            let keys = p.keys.iter().map(|k| k.queued).collect();
            Some((p.queued, groups, tenants, keys))
        })
        .await;
    }
    let view = cluster.view("gw-0").unwrap();
    let pool = view.pools.iter().find(|p| p.pool == line).unwrap();
    assert_eq!(pool.unlined.as_ref().unwrap().queued, 5);
    for w in waiting {
        w.abort();
    }
}

/// Offers, calls and what they took are counted where the metrics are read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offers_and_calls_are_counted() {
    let cluster = InMemoryCluster::new();
    let gws = common::fleet(&cluster, 2, 64, Hierarchical, &config(true));
    for fs in &gws {
        until(true, async || fs.stats().order.on.load(Relaxed)).await;
    }
    let request = || AdmitRequest::new(Uuid::new_v4(), "m", 1).model_cap(1);
    let first = gws[0].admit(request()).await.unwrap();
    let waiting = {
        let (fs, request) = (gws[1].clone(), request());
        tokio::spawn(async move { fs.admit(request).await })
    };
    until(Some(2), async || gws[1].model_load().get("m").copied()).await;
    drop(first);
    // Freed by the one, collected by the other.
    let second = waiting.await.unwrap();
    let (stats, other) = (gws[1].stats(), gws[0].stats());
    until(1, async || stats.order.taken.load(Relaxed)).await;
    assert_eq!(other.order.taken.load(Relaxed), 0);
    assert_eq!(stats.order.lapsed.load(Relaxed), 0);
    let calls = |kind: OrderKind| stats.order.calls[kind as usize].load(Relaxed);
    assert_eq!(calls(OrderKind::Report), 1);
    assert!(calls(OrderKind::Turn) >= 1 && calls(OrderKind::Poll) >= 1);
    drop(second);
}
